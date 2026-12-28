pub mod cases;

#[cfg(target_arch = "wasm32")]
mod web {
    use wasm_bindgen::prelude::*;

    /// All checks as a JSON object `{name: result}`.
    #[wasm_bindgen]
    pub fn selftest() -> String {
        crate::cases::as_json(&crate::cases::run())
    }

    /// JS → Rust → JS string round trip (adds a marker).
    #[wasm_bindgen]
    pub fn echo(s: &str) -> String {
        format!("<{}|{}>", s, s.chars().count())
    }

    /// `n` xorshift steps; the u64 checksum as hex (no BigInt at the boundary).
    #[wasm_bindgen]
    pub fn bench_u64(n: u32) -> String {
        format!("{:x}", crate::cases::bench_u64(n))
    }

    /// The i64 ops folded into a u32 (no formatting, no strings).
    #[wasm_bindgen]
    pub fn i64_checksum() -> u32 {
        crate::cases::i64_checksum()
    }

    /// Leak `n` bytes of `i % 251`; returns their address.
    #[wasm_bindgen]
    pub fn alloc_pattern(n: u32) -> u32 {
        crate::cases::alloc_pattern(n)
    }

    /// A static string, no formatting at all.
    #[wasm_bindgen]
    pub fn constant() -> String {
        "constant-ok".to_string()
    }
}
