#![no_main]
libfuzzer_sys::fuzz_target!(|x: &str| ewsbridge::fuzz::calendar(x));
