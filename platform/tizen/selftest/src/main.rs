fn main() {
    println!("{}", tizen_selftest::cases::as_json(&tizen_selftest::cases::run()));
    println!("i64_checksum = {}", tizen_selftest::cases::i64_checksum());
    println!("bench_u64(10000000) = {:x}", tizen_selftest::cases::bench_u64(10_000_000));
}
