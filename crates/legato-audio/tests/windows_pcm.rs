// On Windows these already run as backend unit tests. Keep exercising the
// packet code on other hosts without building the Windows bindings there.
#![cfg(not(windows))]

use legato_audio::Frame;

#[path = "../src/win/pcm.rs"]
mod pcm;
