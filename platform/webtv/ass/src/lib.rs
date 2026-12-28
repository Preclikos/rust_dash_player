//! The ASS renderer as its own module, for the web TV player: the main
//! module is built without it (`player` feature `ass-render` off) and hands
//! every ASS frame to this one, running in a Worker (`bridge-webtv`'s
//! `WebTvAssOffload`). Frames come back flattened to RGBA — the TV's
//! subtitle overlay is a 2D canvas, no GPU masks.
//!
//! On non-wasm targets this crate is empty.

#![cfg(target_arch = "wasm32")]

use std::collections::HashMap;
use std::sync::Arc;

use js_sys::{Object, Reflect, Uint8Array};
use player::ass::AssScript;
use player::ass_render::{self, AssRenderer, Frame};
use wasm_bindgen::prelude::*;

#[path = "../../player/src/alloc.rs"]
mod alloc;

#[wasm_bindgen(start)]
fn init() {
    console_error_panic_hook::set_once();
    let _ = console_log::init_with_level(log::Level::Info);
}

#[wasm_bindgen]
pub struct AssWorker {
    renderer: AssRenderer,
    scripts: HashMap<u64, Arc<AssScript>>,
}

#[wasm_bindgen]
impl AssWorker {
    #[wasm_bindgen(constructor)]
    #[allow(clippy::new_without_default)]
    pub fn new() -> AssWorker {
        AssWorker { renderer: AssRenderer::new(), scripts: HashMap::new() }
    }

    #[wasm_bindgen(js_name = loadScript)]
    pub fn load_script(&mut self, id: f64, text: String, time_offset_ms: f64) -> bool {
        let Some(mut script) = player::ass::parse(&text) else {
            log::warn!("[ass worker] script {} did not parse", id);
            return false;
        };
        script.shift_events(time_offset_ms as i64);
        log::info!("[ass worker] script {}: {} events", id, script.events.len());
        self.scripts.insert(id as u64, Arc::new(script));
        true
    }

    #[wasm_bindgen(js_name = addFont)]
    pub fn add_font(&mut self, bytes: Vec<u8>) -> u32 {
        self.renderer.add_font(bytes) as u32
    }

    /// One frame, flattened: `{kind: "rgba", left, top, width, height, rgba}`
    /// or `{kind: "empty"}`.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        script: f64,
        events: Vec<u32>,
        time_ms: f64,
        width: i32,
        height: i32,
        par: f64,
        font_size_coeff: f64,
        storage_w: i32,
        storage_h: i32,
        relayout: bool,
    ) -> JsValue {
        let out = Object::new();
        let set = |k: &str, v: JsValue| {
            let _ = Reflect::set(&out, &k.into(), &v);
        };
        let Some(s) = self.scripts.get(&(script as u64)) else {
            set("kind", "empty".into());
            return out.into();
        };
        if relayout {
            self.renderer.reset_layout();
        }
        let frame = Frame {
            width,
            height,
            par,
            font_size_coeff,
            storage: (storage_w > 0 && storage_h > 0).then_some((storage_w, storage_h)),
        };
        let active: Vec<usize> = events.iter().map(|&e| e as usize).collect();
        let imgs = self.renderer.render(s, &active, time_ms as i64, frame);
        match ass_render::composite(&imgs, width, height) {
            Some(c) => {
                set("kind", "rgba".into());
                set("left", c.left.into());
                set("top", c.top.into());
                set("width", c.width.into());
                set("height", c.height.into());
                set("rgba", Uint8Array::from(&c.rgba[..]).into());
            }
            None => set("kind", "empty".into()),
        }
        out.into()
    }
}
