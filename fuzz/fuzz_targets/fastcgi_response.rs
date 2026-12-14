#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    hamster_wheel::fuzz::fastcgi_response(data);
});
