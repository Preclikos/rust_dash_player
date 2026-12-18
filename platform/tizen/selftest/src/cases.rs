//! The checks, shared by the wasm export and the native "expected" binary.
use std::collections::HashMap;
use std::hint::black_box;

pub fn run() -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    let a: u64 = black_box(0x0123_4567_89ab_cdef);
    let b: u64 = black_box(0x0000_0000_dead_beef);
    let s: i64 = black_box(-12_345_678_901_234);
    let k: u32 = black_box(37);
    out.push(("fmt_ints", format!("{} {:x} {}", black_box(u64::MAX) / 3, black_box(0xdead_beef_u64) << 20, s)));
    out.push(("fmt_float", format!("{:.3} {} {:e}", black_box(3.14159f64), black_box(0.1f64 + 0.2), black_box(6.02e23f64))));
    out.push(("u64_mul", format!("{}", a.wrapping_mul(b))));
    out.push(("u64_div_rem", format!("{} {}", a / b, a % b)));
    out.push(("i64_div_rem", format!("{} {}", s / black_box(-7_777i64), s % black_box(-7_777i64))));
    out.push(("u64_shifts", format!("{} {} {}", a << k, a >> k, (s >> k) as u64)));
    out.push(("u64_rotate", format!("{} {}", a.rotate_left(k), a.rotate_right(k))));
    out.push(("u64_bits", format!("{} {} {}", a.leading_zeros(), (a << 4).trailing_zeros(), a.count_ones())));
    out.push(("i64_cmp", format!("{} {} {}", (s < black_box(0)) as u8, (a > b) as u8, black_box(i64::MIN).wrapping_sub(1))));
    out.push(("f64_i64", format!(
        "{} {} {} {}",
        black_box(1.0e15f64 + 0.5) as i64,
        black_box(-2.5e12f64) as i64,
        (black_box(i64::MAX) / 7) as f64,
        black_box(u64::MAX - 1) as f64
    )));
    out.push(("f64_bits", format!("{:x}", (black_box(1.0f64) / 3.0).to_bits())));
    out.push(("sat_casts", format!("{} {} {}", black_box(1.0e30f64) as i32, black_box(f64::NAN) as i64, black_box(-1.0f32) as u8)));
    out.push(("sign_ext", format!("{} {}", black_box(0xffu8) as i8 as i64, black_box(0x8000u16) as i16 as i32)));
    // 1 MiB memset + memcpy + checksums
    let mut buf = vec![0u8; 1 << 20];
    for (i, x) in buf.iter_mut().enumerate() {
        *x = (i as u32).wrapping_mul(2_654_435_761) as u8;
    }
    let mut copy = vec![0xaau8; 1 << 20];
    copy.copy_from_slice(&buf);
    copy[..4096].fill(7);
    let fnv = copy.iter().fold(0x811c_9dc5u32, |h, &x| (h ^ x as u32).wrapping_mul(0x0100_0193));
    let sum64 = copy.chunks_exact(8).fold(0u64, |acc, c| acc.wrapping_add(u64::from_le_bytes(c.try_into().unwrap())));
    out.push(("mem_1mib", format!("{fnv:08x} {sum64:x}")));
    // HashMap (SipHash: u64 rotates and adds)
    let mut m = HashMap::new();
    for i in 0..1000u64 {
        m.insert(format!("k{i}"), i * i);
    }
    let total: u64 = (0..1000u64).map(|i| m[&format!("k{i}")]).sum();
    out.push(("hashmap", format!("{} {}", m.len(), total)));
    out.push(("string", format!("h\u{e9}llo \u{2713} {}", "€".repeat(3))));
    out
}

/// 10M-step u64 xorshift; the checksum keeps it from being optimized out.
pub fn bench_u64(n: u32) -> u64 {
    let mut x: u64 = black_box(0x9e37_79b9_7f4a_7c15);
    let mut acc: u64 = 0;
    for _ in 0..n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        acc = acc.wrapping_add(x);
    }
    acc
}

pub fn as_json(results: &[(&'static str, String)]) -> String {
    let mut s = String::from("{");
    for (i, (k, v)) in results.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("\"{k}\":\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"")));
    }
    s.push('}');
    s
}

/// The 64-bit integer ops folded into a u32, with no formatting involved:
/// tells arithmetic apart from the string/memory path.
pub fn i64_checksum() -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    let mut mix = |v: u64| {
        h = (h ^ v as u32).wrapping_mul(0x0100_0193);
        h = (h ^ (v >> 32) as u32).wrapping_mul(0x0100_0193);
    };
    let mut x: u64 = black_box(0x0123_4567_89ab_cdef);
    for i in 0..300u64 {
        let y = black_box(x ^ (i.wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1);
        let k = (i % 64) as u32;
        mix(x.wrapping_add(y));
        mix(x.wrapping_sub(y));
        mix(x.wrapping_mul(y));
        mix(x / y);
        mix(x % y);
        mix((x as i64 / (y as i64 | 1)) as u64);
        mix((x as i64 % (y as i64 | 1)) as u64);
        mix(x << k);
        mix(x >> k);
        mix(((x as i64) >> k) as u64);
        mix(x.rotate_left(k));
        mix(x.rotate_right(k));
        mix(x.leading_zeros() as u64 | (x.trailing_zeros() as u64) << 8 | (x.count_ones() as u64) << 16);
        mix(((x < y) as u64) | (((x as i64) < (y as i64)) as u64) << 1 | ((x == y) as u64) << 2);
        mix((x as f64) as u64 ^ ((x as i64) as f64).to_bits());
        x = x.rotate_left(7) ^ y.wrapping_mul(3);
    }
    h
}

/// `n` bytes of `i % 251`, leaked; returns the address (forces memory growth
/// for large `n`).
pub fn alloc_pattern(n: u32) -> u32 {
    let v: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
    let p = v.as_ptr() as usize as u32;
    std::mem::forget(v);
    p
}
