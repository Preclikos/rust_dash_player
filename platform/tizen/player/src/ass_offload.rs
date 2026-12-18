//! ASS frames rendered by the second module (`platform/tizen/ass`) in a
//! Worker. The main module is built without the ASS renderer (a third of
//! its code — seconds of compile time on a TV), so this is the only way an
//! ASS frame gets drawn here.
//!
//! The Worker is started on the first ASS script, by the JS loader
//! (`RustPlayerTizen.startAssWorker()`): the host gates every code request
//! (a token appended to the URL by the page's fetch/XHR hook), so the
//! worker script and the wasm are fetched on the page and the Worker runs
//! from a Blob URL — a plain `new Worker(url)` / `importScripts` would
//! bypass the gate. Messages posted before it is ready are queued here.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Object, Reflect, Uint32Array, Uint8Array};
use player::ass_render::{AssOffload, AssRendered, AssRequest, Composite};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

type Done = Box<dyn FnOnce(Option<AssRendered>) + Send>;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Idle,
    Loading,
    Ready,
    Failed,
}

struct Shared {
    state: Cell<State>,
    worker: RefCell<Option<web_sys::Worker>>,
    /// Posted before the worker existed: (message, transfer).
    queue: RefCell<Vec<(Object, Option<js_sys::Array>)>>,
    pending: RefCell<HashMap<u32, Done>>,
    next: Cell<u32>,
    on_message: RefCell<Option<Closure<dyn FnMut(web_sys::MessageEvent)>>>,
}

pub struct TizenAssOffload(Rc<Shared>);

// SAFETY: wasm32 without threads: one thread, so the JS handles inside are
// never touched from another.
unsafe impl Send for TizenAssOffload {}
unsafe impl Sync for TizenAssOffload {}

fn get(obj: &JsValue, key: &str) -> Option<JsValue> {
    Reflect::get(obj, &JsValue::from_str(key)).ok().filter(|v| !v.is_undefined() && !v.is_null())
}

impl TizenAssOffload {
    pub fn new() -> Self {
        TizenAssOffload(Rc::new(Shared {
            state: Cell::new(State::Idle),
            worker: RefCell::new(None),
            queue: RefCell::new(Vec::new()),
            pending: RefCell::new(HashMap::new()),
            next: Cell::new(1),
            on_message: RefCell::new(None),
        }))
    }

    fn fail(shared: &Shared, why: &str) {
        if shared.state.replace(State::Failed) != State::Failed {
            log::warn!("[ass] renderer module unavailable: {why}; ASS subtitles are not shown");
        }
        shared.queue.borrow_mut().clear();
        let waiting: Vec<Done> = shared.pending.borrow_mut().drain().map(|(_, d)| d).collect();
        for done in waiting {
            done(None);
        }
    }

    /// Ask the loader for the worker (once).
    fn ensure_started(&self) {
        if self.0.state.get() != State::Idle {
            return;
        }
        self.0.state.set(State::Loading);
        let start = web_sys::window()
            .and_then(|w| get(&w, "RustPlayerTizen"))
            .and_then(|api| get(&api, "startAssWorker").map(|f| (api, f)))
            .and_then(|(api, f)| f.dyn_into::<js_sys::Function>().ok().map(|f| (api, f)));
        let Some((api, start)) = start else {
            Self::fail(&self.0, "RustPlayerTizen.startAssWorker missing");
            return;
        };
        let promise = match start.call0(&api).map(|p| p.dyn_into::<js_sys::Promise>()) {
            Ok(Ok(p)) => p,
            _ => {
                Self::fail(&self.0, "startAssWorker did not return a promise");
                return;
            }
        };
        let shared = Rc::clone(&self.0);
        wasm_bindgen_futures::spawn_local(async move {
            let t0 = player::rt::perf_now_ms();
            let worker: web_sys::Worker = match JsFuture::from(promise).await {
                Ok(w) => w.unchecked_into(),
                Err(e) => {
                    Self::fail(&shared, &format!("{e:?}"));
                    return;
                }
            };
            let s2 = Rc::clone(&shared);
            let on_message = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |e: web_sys::MessageEvent| {
                let data = e.data();
                if let Some(why) = get(&data, "failed").and_then(|v| v.as_string()) {
                    Self::fail(&s2, &why);
                    return;
                }
                let Some(id) = get(&data, "id").and_then(|v| v.as_f64()) else { return };
                let done = s2.pending.borrow_mut().remove(&(id as u32));
                if let Some(done) = done {
                    done(get(&data, "out").and_then(|o| rendered(&o)));
                }
            });
            worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
            *shared.on_message.borrow_mut() = Some(on_message);
            for (msg, transfer) in shared.queue.borrow_mut().drain(..) {
                post(&worker, &msg, transfer.as_ref());
            }
            *shared.worker.borrow_mut() = Some(worker);
            shared.state.set(State::Ready);
            log::info!("[ass] renderer module ready in a Worker after {:.0} ms", player::rt::perf_now_ms() - t0);
        });
    }

    fn send(&self, msg: Object, transfer: Option<js_sys::Array>) {
        self.ensure_started();
        match self.0.state.get() {
            State::Ready => {
                if let Some(w) = self.0.worker.borrow().as_ref() {
                    post(w, &msg, transfer.as_ref());
                }
            }
            State::Loading => self.0.queue.borrow_mut().push((msg, transfer)),
            State::Idle | State::Failed => {}
        }
    }
}

fn post(worker: &web_sys::Worker, msg: &Object, transfer: Option<&js_sys::Array>) {
    let r = match transfer {
        Some(t) => worker.post_message_with_transfer(msg, t),
        None => worker.post_message(msg),
    };
    if let Err(e) = r {
        log::warn!("[ass] post to the worker failed: {e:?}");
    }
}

impl AssOffload for TizenAssOffload {
    fn available(&self) -> bool {
        self.0.state.get() != State::Failed
    }

    fn load_script(&self, id: u64, source: &player::ass::AssSource) {
        let m = Object::new();
        let _ = Reflect::set(&m, &"type".into(), &"script".into());
        let _ = Reflect::set(&m, &"id".into(), &(id as f64).into());
        let _ = Reflect::set(&m, &"text".into(), &JsValue::from_str(&source.text));
        let _ = Reflect::set(&m, &"offset".into(), &(source.time_offset_ms as f64).into());
        self.send(m, None);
    }

    fn add_font(&self, bytes: Arc<[u8]>) {
        let m = Object::new();
        let arr = Uint8Array::from(&bytes[..]);
        let _ = Reflect::set(&m, &"type".into(), &"font".into());
        let _ = Reflect::set(&m, &"bytes".into(), &arr);
        self.send(m, Some(js_sys::Array::of1(&arr.buffer())));
    }

    fn render(&self, request: AssRequest, done: Done) {
        if self.0.state.get() == State::Failed {
            done(None);
            return;
        }
        let id = self.0.next.get();
        self.0.next.set(id.wrapping_add(1));
        self.0.pending.borrow_mut().insert(id, done);
        let m = Object::new();
        let f = &request.frame;
        let (sw, sh) = f.storage.unwrap_or((0, 0));
        let set = |k: &str, v: JsValue| {
            let _ = Reflect::set(&m, &k.into(), &v);
        };
        set("type", "render".into());
        set("id", id.into());
        set("script", (request.script as f64).into());
        set("events", Uint32Array::from(&request.events[..]).into());
        set("time", (request.time_ms as f64).into());
        set("w", f.width.into());
        set("h", f.height.into());
        set("par", f.par.into());
        set("coeff", f.font_size_coeff.into());
        set("sw", sw.into());
        set("sh", sh.into());
        set("relayout", request.relayout.into());
        self.send(m, None);
    }
}

fn rendered(out: &JsValue) -> Option<AssRendered> {
    let num = |k: &str| get(out, k).and_then(|v| v.as_f64()).unwrap_or(0.0);
    match get(out, "kind")?.as_string()?.as_str() {
        "rgba" => Some(AssRendered::Rgba(Composite {
            left: num("left") as i32,
            top: num("top") as i32,
            width: num("width") as u32,
            height: num("height") as u32,
            rgba: get(out, "rgba")?.dyn_into::<Uint8Array>().ok()?.to_vec(),
        })),
        _ => {
            if let Some(err) = get(out, "error").and_then(|v| v.as_string()) {
                log::warn!("[ass] worker render failed: {err}");
            }
            None
        }
    }
}
