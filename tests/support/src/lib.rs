use docmux::html::HTMLRaw;
use docmux::markdown::Options;
use docmux::{
    Document,
    Error,
    NODE_ROOT,
    NodeKind,
    Span,
    Walk,
    WalkEvent,
    Workspace,
    adf,
    docx,
    html,
    markdown,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs;
use std::sync::{Mutex, MutexGuard, PoisonError};

pub mod package;

pub const OUTPUT_BYTES_MAX: usize = 32 << 20;

pub static DOCUMENT: Mutex<Document> = Mutex::new(Document::EMPTY);
pub static OUTPUT: Mutex<[u8; OUTPUT_BYTES_MAX]> = Mutex::new([0; OUTPUT_BYTES_MAX]);
pub static SCRATCH: Mutex<[u8; OUTPUT_BYTES_MAX]> = Mutex::new([0; OUTPUT_BYTES_MAX]);
pub static WORKSPACE: Mutex<Workspace> = Mutex::new(Workspace::EMPTY);
static SERIAL: Mutex<()> = Mutex::new(());

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static HEAP_CALL_COUNT: Cell<u64> = const { Cell::new(0) };
}

#[derive(Debug)]
pub struct Buffers<'a> {
    pub output: &'a mut [u8],
    pub scratch: &'a mut [u8],
}

#[derive(Debug)]
pub struct CountingAllocator;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        assert!(layout.size() != 0);

        heap_call_record();

        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        assert!(!pointer.is_null());
        assert!(layout.size() != 0);

        heap_call_record();

        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size_new: usize) -> *mut u8 {
        assert!(!pointer.is_null());
        assert!(layout.size() != 0);
        assert!(size_new != 0);

        heap_call_record();

        unsafe { System.realloc(pointer, layout, size_new) }
    }
}

fn heap_call_record() {
    let armed = ARMED.try_with(Cell::get).unwrap_or(false);

    if !armed {
        return;
    }

    HEAP_CALL_COUNT.try_with(|count| count.set(count.get() + 1)).unwrap_or_default();
}

pub fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn guarded<R, F: FnOnce() -> R>(body: F) -> R {
    HEAP_CALL_COUNT.with(|count| count.set(0));
    ARMED.with(|armed| armed.set(true));

    assert!(ARMED.with(Cell::get));

    let result = body();

    ARMED.with(|armed| armed.set(false));
    let heap_call_count = HEAP_CALL_COUNT.with(Cell::get);

    assert!(!ARMED.with(Cell::get));
    assert!(heap_call_count == 0, "conversion touched the heap {heap_call_count} times");

    result
}

#[must_use]
pub fn fixture(name: &str) -> Vec<u8> {
    assert_ne!(name, "");

    let path = format!("{}/../../tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let bytes = fs::read(&path).unwrap_or_else(|error| panic!("{path}: {error}"));

    assert_ne!(bytes.len(), 0);

    bytes
}

pub fn conversion_ok<T>(step: &str, result: Result<T, Error>) -> T {
    assert_ne!(step, "");

    result.unwrap_or_else(|error| panic!("{step}: {error}"))
}

#[derive(Debug, Default)]
struct Visible {
    hrefs: Vec<Vec<u8>>,
    text: Vec<u8>,
}

impl Visible {
    fn loss_check(&self, after: &Self) {
        let mut text_after = after.text.iter();
        let text_kept = self.text.iter().all(|byte| text_after.any(|kept| kept == byte));
        let mut hrefs_after = after.hrefs.iter();
        let hrefs_kept = self.hrefs.iter().all(|href| hrefs_after.any(|kept| kept == href));

        assert!(text_kept, "ADF round trip lost text");
        assert!(hrefs_kept, "ADF round trip lost a link target");
    }
}

fn visible(document: &Document) -> Visible {
    assert!(document.node_count() >= 1);

    let mut visible = Visible::default();
    let mut walk = Walk::new(document, NODE_ROOT);

    for _ in 0..document.node_count() * 2 {
        let Some(event) = walk.next(document) else {
            break;
        };

        let WalkEvent::Enter(index) = event else {
            continue;
        };

        let (text, href) = match document.node(index).kind {
            NodeKind::Text { href, text, .. } => (text, href),
            NodeKind::Image { alternative, href, url } => {
                (alternative, if href.is_empty() { url } else { href })
            }
            NodeKind::HTMLBlock { text } | NodeKind::HTMLInline { text } => (text, Span::EMPTY),
            NodeKind::BlockQuote
            | NodeKind::CodeBlock { .. }
            | NodeKind::Document
            | NodeKind::HardBreak
            | NodeKind::Heading { .. }
            | NodeKind::List { .. }
            | NodeKind::ListItem { .. }
            | NodeKind::Paragraph
            | NodeKind::Table { .. }
            | NodeKind::TableCell { .. }
            | NodeKind::TableRow { .. }
            | NodeKind::ThematicBreak
            | NodeKind::Unused => continue,
        };

        let href = document.span_bytes(href);
        let text = document.span_bytes(text).iter().filter(|byte| !byte.is_ascii_whitespace());

        visible.text.extend(text);

        if href.is_empty() {
            continue;
        }

        if visible.hrefs.last().is_none_or(|last| last != href) {
            visible.hrefs.push(href.to_vec());
        }
    }

    visible
}

fn linked_runs(document: &Document) -> Vec<(Vec<u8>, String)> {
    assert!(document.node_count() >= 1);

    let mut runs: Vec<(Vec<u8>, String)> = Vec::new();
    let mut walk = Walk::new(document, NODE_ROOT);

    for _ in 0..document.node_count() * 2 {
        let Some(event) = walk.next(document) else {
            break;
        };

        let WalkEvent::Enter(index) = event else {
            continue;
        };

        let (text, href) = match document.node(index).kind {
            NodeKind::Text { href, text, .. } => (text, url_line_free(document.span_bytes(href))),
            NodeKind::Image { alternative, href, url } => {
                let link = [&b" link "[..], &url_line_free(document.span_bytes(href))].concat();
                let suffix = if href.is_empty() { &[][..] } else { &link[..] };
                let image = [&b"image "[..], &url_line_free(document.span_bytes(url)), suffix];

                (alternative, image.concat())
            }
            NodeKind::HTMLBlock { text } | NodeKind::HTMLInline { text } => (text, Vec::new()),
            NodeKind::BlockQuote
            | NodeKind::CodeBlock { .. }
            | NodeKind::Document
            | NodeKind::HardBreak
            | NodeKind::Heading { .. }
            | NodeKind::List { .. }
            | NodeKind::ListItem { .. }
            | NodeKind::Paragraph
            | NodeKind::Table { .. }
            | NodeKind::TableCell { .. }
            | NodeKind::TableRow { .. }
            | NodeKind::ThematicBreak
            | NodeKind::Unused => continue,
        };

        let visible: String = String::from_utf8_lossy(document.span_bytes(text))
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();

        if visible.is_empty() {
            continue;
        }

        match runs.last_mut() {
            Some(last) if last.0 == href => last.1.push_str(&visible),
            Some(_) | None => runs.push((href, visible)),
        }
    }

    assert!(runs.iter().all(|run| !run.1.is_empty()));

    runs
}

fn url_line_free(url: &[u8]) -> Vec<u8> {
    let free: Vec<u8> =
        url.iter().copied().filter(|&byte| byte != b'\n' && byte != b'\r').collect();

    assert!(free.len() <= url.len());

    free
}

pub fn fixed_points_check(
    document: &mut Document,
    workspace: &mut Workspace,
    buffers: Buffers<'_>,
) {
    assert!(document.node_count() >= 1);
    assert_ne!(buffers.output, []);
    assert_ne!(buffers.scratch, []);

    let Buffers { output, scratch } = buffers;
    let before = visible(document);
    let runs_before = linked_runs(document);
    let adf_length = conversion_ok("adf write", adf::write(document, output)) as usize;
    let markdown_length = conversion_ok("markdown write", markdown::write(document, scratch));
    let markdown_first = scratch[..markdown_length as usize].to_vec();

    conversion_ok("adf reread", adf::read(&output[..adf_length], document));

    before.loss_check(&visible(document));

    let adf_again = conversion_ok("adf rewrite", adf::write(document, scratch)) as usize;

    assert!(output[..adf_length] == scratch[..adf_again], "ADF write is not a fixed point");

    let markdown_read = markdown::read(&markdown_first, Options::GFM, workspace, document);

    conversion_ok("markdown reread", markdown_read);

    assert!(
        runs_before == linked_runs(document),
        "Markdown round trip changed the text or what each link covers",
    );

    let markdown_again = conversion_ok("markdown rewrite", markdown::write(document, output));

    assert!(
        markdown_first == output[..markdown_again as usize],
        "Markdown write is not a fixed point",
    );
}

pub fn writers_all(document: &mut Document, workspace: &mut Workspace) {
    assert!(document.node_count() >= 1);

    let mut output = OUTPUT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut scratch = SCRATCH.lock().unwrap_or_else(PoisonError::into_inner);

    fixed_points_check(
        document,
        workspace,
        Buffers { output: &mut output[..], scratch: &mut scratch[..] },
    );

    let markdown_length =
        conversion_ok("markdown write", markdown::write(document, &mut output[..])) as usize;

    assert!(markdown_length <= output.len());

    let markdown_read =
        markdown::read(&output[..markdown_length], Options::GFM, workspace, document);

    conversion_ok("markdown read", markdown_read);
    conversion_ok("html write", html::write(document, HTMLRaw::Escape, &mut scratch[..]));

    let adf_length = conversion_ok("adf write", adf::write(document, &mut output[..])) as usize;

    assert!(adf_length <= output.len());

    conversion_ok("adf read", adf::read(&output[..adf_length], document));

    let docx_length =
        conversion_ok("docx write", docx::write(document, workspace, &mut scratch[..])) as usize;

    assert!(docx_length <= scratch.len());

    conversion_ok("docx read", docx::read(&scratch[..docx_length], workspace, document));

    assert!(document.node_count() >= 1);
}
