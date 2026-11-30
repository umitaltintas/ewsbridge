#![no_main]
libfuzzer_sys::fuzz_target!(|x: &[u8]| ewsbridge::fuzz::outgoing(x));
