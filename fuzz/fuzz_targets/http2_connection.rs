#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hamster_wheel::fuzz::http2_connection(data);
});
