fn main() {
    println!("{}", webtv_selftest::cases::as_json(&webtv_selftest::cases::run()));
    println!("i64_checksum = {}", webtv_selftest::cases::i64_checksum());
    println!("bench_u64(10000000) = {:x}", webtv_selftest::cases::bench_u64(10_000_000));
}
