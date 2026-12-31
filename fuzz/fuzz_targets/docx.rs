#![no_main]

use docmux::docx;
use docmux_support::package::docx_package;
use docmux_support::{DOCUMENT, WORKSPACE, writers_all};
use libfuzzer_sys::fuzz_target;
use std::borrow::Cow;
use std::sync::PoisonError;

fuzz_target!(|data: &[u8]| {
    let mut document = DOCUMENT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut workspace = WORKSPACE.lock().unwrap_or_else(PoisonError::into_inner);

    let archive = if data.starts_with(b"PK") {
        Cow::Borrowed(data)
    } else {
        Cow::Owned(docx_package(data))
    };

    if docx::read(&archive, &mut workspace, &mut document).is_ok() {
        writers_all(&mut document, &mut workspace);
    }
});
