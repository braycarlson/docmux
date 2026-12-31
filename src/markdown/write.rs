use crate::bytes::{
    DECIMAL_DIGIT_COUNT_MAX,
    Sink,
    decimal_format_u32,
    range_from_usize,
    u16_from_usize,
    u32_from_usize,
};
use crate::document::{
    Alignment,
    DEPTH_MAX,
    Document,
    HEADING_LEVEL_MAX,
    Marks,
    NODE_NONE,
    NODE_ROOT,
    Node,
    NodeKind,
    Span,
    TEXT_BYTES_MAX,
    TaskState,
    Walk,
    WalkEvent,
};
use crate::error::Result;
use crate::markdown::block::{COLUMN_COUNT_MAX, LIST_START_DIGIT_COUNT_MAX, html_block_kind};
use crate::markdown::inline::{
    char_after,
    char_before,
    email_domain_ok,
    email_local_ok,
    is_punctuation_char,
    is_unicode_whitespace,
};
use core::cmp::Reverse;
use core::iter::successors;
use core::ops::Range;

const BLOCK_COUNT_LENGTH: u32 = DEPTH_MAX as u32 + 2;
const CLOSED_HISTORY_MAX: u32 = 64;
const PENDING_MAX: u32 = CLOSED_HISTORY_MAX * 4 + 2;
const LIST_MARKER_BYTES_MAX: u32 = DECIMAL_DIGIT_COUNT_MAX + 6;
const LIST_NUMBER_MAX: u32 = 999_999_999;
const ENTITY_WINDOW_BYTES: u32 = 12;
const GAP_COUNT_MAX: u32 = OPEN_MARK_COUNT_MAX * 3 + CLOSED_HISTORY_MAX * 2;
const GAP_SCAN_BYTES: u32 = 10;
const OPEN_MARK_COUNT_MAX: u32 = 4;
const PREFIX_BYTES_MAX: usize = 256;
const SEGMENT_COUNT_MAX: u32 = DEPTH_MAX as u32 + 1;
const WHITESPACE_PENDING_BYTES_MAX: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenMark {
    Emphasis,
    Link(Span),
    Strikethrough,
    Strong,
}

impl OpenMark {
    const fn delimiter(self) -> &'static [u8] {
        match self {
            Self::Emphasis => b"*",
            Self::Link(_) => b"[",
            Self::Strikethrough => b"~~",
            Self::Strong => b"**",
        }
    }

    const fn is_link(self) -> bool {
        matches!(self, Self::Link(_))
    }

    const fn underscorable(self) -> bool {
        matches!(self, Self::Emphasis | Self::Strong)
    }

    fn wanted(self, marks: Marks, href: Span) -> bool {
        assert!(!marks.contains(Marks::CODE));
        assert!(href.end() <= TEXT_BYTES_MAX);

        match self {
            Self::Emphasis => marks.contains(Marks::EMPHASIS),
            Self::Link(open_href) => open_href == href,
            Self::Strikethrough => marks.contains(Marks::STRIKETHROUGH),
            Self::Strong => marks.contains(Marks::STRONG),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ListStyle {
    ordered: bool,
    start: u32,
    tight: bool,
}

#[derive(Clone, Copy, Debug)]
struct MarksTarget {
    href: Span,
    marks: Marks,
    word_next: Option<TextBlock>,
}

impl MarksTarget {
    const fn of(marks: Marks, href: Span) -> Self {
        assert!(href.end() <= TEXT_BYTES_MAX);

        Self { href, marks, word_next: None }
    }
}

#[derive(Clone, Copy, Debug)]
struct PrefixSegment {
    length: u16,
    marker_pending: bool,
    settled_length: u16,
    start: u16,
}

impl PrefixSegment {
    const EMPTY: Self = Self { length: 0, marker_pending: false, settled_length: 0, start: 0 };
}

type Pending = [(u8, Option<u32>); PENDING_MAX as usize];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recheck {
    Absent,
    Dropped,
    Fused,
    Kept,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextBlock {
    Cell,
    Heading,
    Paragraph,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClosedMark {
    closer: u32,
    inner: Option<u8>,
    live: bool,
    mark: OpenMark,
    opener: u32,
    preceding: Option<u8>,
}

impl ClosedMark {
    const DEAD: Self = Self {
        closer: 0,
        inner: None,
        live: false,
        mark: OpenMark::Emphasis,
        opener: 0,
        preceding: None,
    };

    fn delimiter_length(self) -> u32 {
        u32_from_usize(self.mark.delimiter().len())
    }
}

#[derive(Clone, Copy, Debug)]
struct CodeDelimiters {
    fence_length: u32,
    pad: bool,
}

#[derive(Clone, Copy, Debug)]
struct CodeGroup {
    end: u32,
    first: u32,
    start: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Guard {
    Closed { closer: u32, delimiter: &'static [u8] },
    None,
    Open,
}

#[derive(Debug)]
struct Gaps {
    count: usize,
    offsets: [u32; GAP_COUNT_MAX as usize],
}

impl Gaps {
    fn span_removed(&mut self, removed: Range<u32>) {
        assert!(removed.start < removed.end);
        assert!(self.count < self.offsets.len());

        let length = removed.end - removed.start;

        for offset in &mut self.offsets[..self.count] {
            assert!(!(removed.start + 1..removed.end).contains(offset));

            if *offset > removed.start {
                *offset -= length;
            }
        }

        self.offsets[self.count] = removed.start;
        self.count += 1;
        self.offsets[..self.count].sort_unstable();
    }

    fn pair_removed(&mut self, closed: ClosedMark) {
        assert!(closed.opener + closed.delimiter_length() <= closed.closer);
        assert!(self.count + 2 <= self.offsets.len());

        for offset in &mut self.offsets[..self.count] {
            *offset = offset_after_pair_removal(*offset, closed);
        }

        self.offsets[self.count] = closed.opener;
        self.offsets[self.count + 1] = closed.closer - closed.delimiter_length();
        self.count += 2;
        self.offsets[..self.count].sort_unstable();
    }
}

#[derive(Clone, Copy, Debug)]
struct Lookahead {
    bytes: [u8; ENTITY_WINDOW_BYTES as usize - 1],
    length: u8,
}

impl Lookahead {
    const EMPTY: Self = Self { bytes: [0; ENTITY_WINDOW_BYTES as usize - 1], length: 0 };

    fn fill_from(&mut self, bytes: &[u8]) {
        let start = usize::from(self.length);
        let count = bytes.len().min(self.bytes.len() - start);

        self.bytes[start..start + count].copy_from_slice(&bytes[..count]);
        self.length += u8::try_from(count).unwrap_or(u8::MAX);

        assert!(usize::from(self.length) <= self.bytes.len());
    }

    const fn full(&self) -> bool {
        self.length as usize == self.bytes.len()
    }
}

#[derive(Clone, Copy, Debug)]
struct TextContext {
    block: TextBlock,
    following: Option<u8>,
    in_link: bool,
    line_first: Option<u32>,
    line_start: bool,
    lookahead: Lookahead,
}

impl TextContext {
    const CELL: Self = Self::of(TextBlock::Cell);
    const HEADING: Self = Self::of(TextBlock::Heading);
    const PARAGRAPH: Self = Self::of(TextBlock::Paragraph);

    const fn of(block: TextBlock) -> Self {
        Self {
            block,
            following: None,
            in_link: false,
            line_first: None,
            line_start: false,
            lookahead: Lookahead::EMPTY,
        }
    }
}

#[derive(Debug)]
struct Writer<'a, 'b, 'c> {
    block_count: [u32; BLOCK_COUNT_LENGTH as usize],
    block_start: bool,
    document: &'c Document,
    cell_current: u32,
    code_group: Option<CodeGroup>,
    code_skip_count: u32,
    core_first: Option<u8>,
    line_first: Option<u32>,
    inline_current: u32,
    list_bullet: [u8; SEGMENT_COUNT_MAX as usize],
    list_index: [u32; SEGMENT_COUNT_MAX as usize],
    list_tight: [bool; SEGMENT_COUNT_MAX as usize],
    open_count: u32,
    open_guards: [Guard; OPEN_MARK_COUNT_MAX as usize],
    closed_count: u8,
    closed_history: [ClosedMark; CLOSED_HISTORY_MAX as usize],
    closed_last: Option<u8>,
    closed_of_open: [Option<u8>; OPEN_MARK_COUNT_MAX as usize],
    open_marks: [OpenMark; OPEN_MARK_COUNT_MAX as usize],
    open_offsets: [u32; OPEN_MARK_COUNT_MAX as usize],
    open_preceding: [Option<u8>; OPEN_MARK_COUNT_MAX as usize],
    prefix: [u8; PREFIX_BYTES_MAX],
    prefix_length: u32,
    punctuation_tail: Option<(u32, u32)>,
    segment_count: u32,
    segments: [PrefixSegment; SEGMENT_COUNT_MAX as usize],
    sink: &'b mut Sink<'a>,
    whitespace_pending: [u8; WHITESPACE_PENDING_BYTES_MAX as usize],
    whitespace_pending_length: u32,
}

pub fn write(document: &Document, output: &mut [u8]) -> Result<u32> {
    document.well_formed()?;

    assert!(document.node_count() >= 1);
    assert!(document.node(NODE_ROOT).kind == NodeKind::Document);

    let mut sink = Sink::new(output);

    let mut writer = Writer {
        block_count: [0; BLOCK_COUNT_LENGTH as usize],
        block_start: true,
        document,
        cell_current: NODE_NONE,
        code_group: None,
        code_skip_count: 0,
        core_first: None,
        line_first: None,
        inline_current: NODE_NONE,
        list_bullet: [0; SEGMENT_COUNT_MAX as usize],
        list_index: [0; SEGMENT_COUNT_MAX as usize],
        list_tight: [true; SEGMENT_COUNT_MAX as usize],
        open_count: 0,
        closed_count: 0,
        closed_history: [ClosedMark::DEAD; CLOSED_HISTORY_MAX as usize],
        closed_last: None,
        closed_of_open: [None; OPEN_MARK_COUNT_MAX as usize],
        open_marks: [OpenMark::Strong; OPEN_MARK_COUNT_MAX as usize],
        open_guards: [Guard::None; OPEN_MARK_COUNT_MAX as usize],
        open_offsets: [0; OPEN_MARK_COUNT_MAX as usize],
        open_preceding: [None; OPEN_MARK_COUNT_MAX as usize],
        prefix: [0; PREFIX_BYTES_MAX],
        prefix_length: 0,
        punctuation_tail: None,
        segment_count: 0,
        segments: [PrefixSegment::EMPTY; SEGMENT_COUNT_MAX as usize],
        sink: &mut sink,
        whitespace_pending: [0; WHITESPACE_PENDING_BYTES_MAX as usize],
        whitespace_pending_length: 0,
    };

    let mut walk = Walk::new(document, NODE_ROOT);

    for _ in 0..document.node_count() * 2 {
        let Some(event) = walk.next(document) else {
            break;
        };

        match event {
            WalkEvent::Enter(index) => writer.enter(index, &mut walk)?,
            WalkEvent::Leave(index) => writer.leave(index)?,
        }
    }

    assert!(writer.segment_count == 0);
    assert!(writer.open_count == 0);

    Ok(sink.length())
}

impl Writer<'_, '_, '_> {
    fn heading(&mut self, index: u32, level: u8) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(self.document.node(index).kind == NodeKind::Heading { level });
        assert!(level >= 1);
        assert!(level <= HEADING_LEVEL_MAX);

        self.line_begin()?;
        self.sink.write_repeat(b'#', u32::from(level))?;
        self.sink.write(b" ")?;
        self.inline_children(index)?;

        self.sink.write(b"\n")
    }

    fn html_block(&mut self, text: Span) -> Result<()> {
        assert!(text.end() <= self.document.text_length());

        let html = self.document.span_bytes(text);
        let indentation = html.iter().take_while(|&&byte| matches!(byte, b' ' | b'\t')).count();

        assert!(indentation <= html.len());

        self.code_lines(&html[indentation..])
    }

    fn enter(&mut self, index: u32, walk: &mut Walk) -> Result<()> {
        assert!(index < self.document.node_count());

        let node = *self.document.node(index);
        let depth = usize::from(node.depth);

        if node.kind == NodeKind::Paragraph {
            if self.paragraph_is_blank(index) {
                walk.skip_children(self.document);

                return Ok(());
            }
        }

        let separated = self.block_separated_is(node);

        if separated {
            self.block_separate(depth)?;
        }

        self.block_count[depth + 1] = 0;

        match node.kind {
            NodeKind::Document | NodeKind::TableRow { .. } | NodeKind::TableCell { .. } => {}
            NodeKind::Paragraph => {
                self.line_begin()?;
                self.inline_children(index)?;
                self.sink.write(b"\n")?;
                walk.skip_children(self.document);
            }
            NodeKind::Heading { level } => {
                self.heading(index, level)?;
                walk.skip_children(self.document);
            }
            NodeKind::BlockQuote => self.segment_push(b"> ", false, 2),
            NodeKind::List { ordered, start, tight } => {
                self.list_enter(index, depth, ListStyle { ordered, start, tight });
            }
            NodeKind::ListItem { task } => self.list_item_enter(index, task),
            NodeKind::CodeBlock { language } => {
                self.code_block(index, language)?;
                walk.skip_children(self.document);
            }
            NodeKind::ThematicBreak => {
                self.line_begin()?;
                self.sink.write(if self.segment_count > 0 { b"___\n" } else { b"---\n" })?;
            }
            NodeKind::Table { .. } => {
                self.table(index)?;
                walk.skip_children(self.document);
            }
            NodeKind::HTMLBlock { text } => self.html_block(text)?,

            NodeKind::Text { .. }
            | NodeKind::HardBreak
            | NodeKind::HTMLInline { .. }
            | NodeKind::Image { .. } => {
                unreachable!("inline nodes are rendered by their block parent");
            }
            NodeKind::Unused => unreachable!("unused node reached by walk"),
        }

        if separated {
            self.block_count[depth] += 1;
        }

        Ok(())
    }

    fn leave(&mut self, index: u32) -> Result<()> {
        assert!(index < self.document.node_count());

        let node = *self.document.node(index);

        match node.kind {
            NodeKind::BlockQuote | NodeKind::ListItem { .. } => {
                if !self.child_renders(index) {
                    self.line_blank()?;
                }

                self.segment_pop();
            }

            NodeKind::Document
            | NodeKind::Paragraph
            | NodeKind::Heading { .. }
            | NodeKind::List { .. }
            | NodeKind::CodeBlock { .. }
            | NodeKind::ThematicBreak
            | NodeKind::Table { .. }
            | NodeKind::TableRow { .. }
            | NodeKind::TableCell { .. }
            | NodeKind::HTMLBlock { .. }
            | NodeKind::Text { .. }
            | NodeKind::HardBreak
            | NodeKind::HTMLInline { .. }
            | NodeKind::Image { .. } => {}
            NodeKind::Unused => unreachable!("unused node reached by walk"),
        }

        Ok(())
    }

    fn block_separated_is(&self, node: Node) -> bool {
        assert!(node.parent < self.document.node_count());

        let parent_kind = self.document.node(node.parent).kind;

        let in_tight_item = matches!(parent_kind, NodeKind::ListItem { .. })
            && self.list_is_tight(self.document.node(node.parent).parent);

        let tight_item =
            matches!(node.kind, NodeKind::ListItem { .. }) && self.list_is_tight(node.parent);

        node.kind.is_block()
            && !in_tight_item
            && !tight_item
            && !matches!(node.kind, NodeKind::TableRow { .. } | NodeKind::TableCell { .. })
    }

    fn list_is_tight(&self, list: u32) -> bool {
        assert!(list < self.document.node_count());
        assert!(matches!(self.document.node(list).kind, NodeKind::List { .. }));

        self.list_tight[usize::from(self.document.node(list).depth)]
    }

    fn paragraph_is_blank(&self, paragraph: u32) -> bool {
        assert!(paragraph < self.document.node_count());
        assert!(self.document.node(paragraph).kind == NodeKind::Paragraph);

        let document = self.document;
        let mut children = document.children(paragraph);

        for _ in 0..document.node_count() {
            let Some(child) = children.next(document) else {
                return true;
            };

            if !self.inline_is_blank(child) {
                return false;
            }
        }

        true
    }

    fn inline_is_blank(&self, index: u32) -> bool {
        assert!(index < self.document.node_count());

        match self.document.node(index).kind {
            NodeKind::HardBreak => true,
            NodeKind::Text { href, marks, text } => {
                let bytes = self.document.span_bytes(text);

                url_line_free_length(self.document.span_bytes(href)) == 0
                    && !marks.contains(Marks::CODE)
                    && bytes.iter().all(u8::is_ascii_whitespace)
            }
            NodeKind::BlockQuote
            | NodeKind::CodeBlock { .. }
            | NodeKind::Document
            | NodeKind::Heading { .. }
            | NodeKind::HTMLBlock { .. }
            | NodeKind::HTMLInline { .. }
            | NodeKind::Image { .. }
            | NodeKind::List { .. }
            | NodeKind::ListItem { .. }
            | NodeKind::Paragraph
            | NodeKind::Table { .. }
            | NodeKind::TableCell { .. }
            | NodeKind::TableRow { .. }
            | NodeKind::ThematicBreak
            | NodeKind::Unused => false,
        }
    }

    fn block_renders(&self, index: u32) -> bool {
        assert!(index < self.document.node_count());

        self.document.node(index).kind != NodeKind::Paragraph || !self.paragraph_is_blank(index)
    }

    fn child_renders(&self, parent: u32) -> bool {
        assert!(parent < self.document.node_count());

        let document = self.document;
        let mut children = document.children(parent);

        for _ in 0..document.node_count() {
            let Some(child) = children.next(document) else {
                return false;
            };

            if self.block_renders(child) {
                return true;
            }
        }

        false
    }

    fn interrupts_paragraph(&self, index: u32) -> bool {
        assert!(index < self.document.node_count());

        let document = self.document;

        match document.node(index).kind {
            NodeKind::BlockQuote
            | NodeKind::CodeBlock { .. }
            | NodeKind::Heading { .. }
            | NodeKind::ThematicBreak => true,
            NodeKind::List { ordered, start, .. } => {
                let item_first = document.node(index).child_first;

                (!ordered || start == 1) && self.child_renders(item_first)
            }
            NodeKind::Document
            | NodeKind::HardBreak
            | NodeKind::HTMLBlock { .. }
            | NodeKind::HTMLInline { .. }
            | NodeKind::Image { .. }
            | NodeKind::ListItem { .. }
            | NodeKind::Paragraph
            | NodeKind::Table { .. }
            | NodeKind::TableCell { .. }
            | NodeKind::TableRow { .. }
            | NodeKind::Text { .. }
            | NodeKind::Unused => false,
        }
    }

    fn item_needs_blank(&self, item: u32) -> bool {
        assert!(item < self.document.node_count());

        let document = self.document;
        let mut children = document.children(item);
        let mut paragraph_previous = false;
        let mut table_previous = false;

        for _ in 0..document.node_count() {
            let Some(child) = children.next(document) else {
                return false;
            };

            if !self.block_renders(child) {
                continue;
            }

            if paragraph_previous {
                if !self.interrupts_paragraph(child) {
                    return true;
                }
            }

            if table_previous {
                let interrupts_table = matches!(
                    document.node(child).kind,
                    NodeKind::CodeBlock { .. } | NodeKind::Heading { .. } | NodeKind::ThematicBreak,
                );

                if !interrupts_table {
                    return true;
                }
            }

            let leaf = self.leaf_last(child).map(|leaf| document.node(leaf).kind);

            paragraph_previous = leaf == Some(NodeKind::Paragraph);
            table_previous = matches!(leaf, Some(NodeKind::Table { .. }));
        }

        false
    }

    fn leaf_last(&self, index: u32) -> Option<u32> {
        assert!(index < self.document.node_count());

        let document = self.document;
        let mut node = index;

        for _ in 0..=DEPTH_MAX {
            let container = matches!(
                document.node(node).kind,
                NodeKind::BlockQuote | NodeKind::List { .. } | NodeKind::ListItem { .. },
            );

            if !container {
                return Some(node);
            }

            node = self.child_rendered_last(node)?;
        }

        unreachable!("node {index} nests deeper than the depth limit")
    }

    fn child_rendered_last(&self, parent: u32) -> Option<u32> {
        assert!(parent < self.document.node_count());

        let document = self.document;
        let mut children = document.children(parent);
        let mut last = None;

        for _ in 0..document.node_count() {
            let Some(child) = children.next(document) else {
                break;
            };

            if self.block_renders(child) {
                last = Some(child);
            }
        }

        last
    }

    fn list_needs_blank(&self, list: u32) -> bool {
        assert!(list < self.document.node_count());
        assert!(matches!(self.document.node(list).kind, NodeKind::List { .. }));

        let document = self.document;
        let mut items = document.children(list);

        for _ in 0..document.node_count() {
            let Some(item) = items.next(document) else {
                return false;
            };

            if self.item_needs_blank(item) {
                return true;
            }
        }

        false
    }

    fn list_bullet_pick(&self, index: u32, depth: usize, ordered: bool) -> u8 {
        assert!(depth < SEGMENT_COUNT_MAX as usize);
        assert!(index < self.document.node_count());

        let previous = self.list_bullet[depth];

        assert!(matches!(previous, 0 | b'-' | b'*' | b'+' | b'.' | b')'));

        if ordered {
            return if previous == b'.' { b')' } else { b'.' };
        }

        let stacked = self.list_stacked_bullet(index);

        b"-*+"
            .iter()
            .copied()
            .find(|&bullet| bullet != previous && Some(bullet) != stacked)
            .unwrap_or(b'-')
    }

    fn list_stacked_bullet(&self, index: u32) -> Option<u8> {
        assert!(index < self.document.node_count());

        let item = self.document.node(index).parent;

        let marker_pending =
            self.segment_count > 0 && self.segments[self.segment_count as usize - 1].marker_pending;

        if !marker_pending {
            return None;
        }

        if !matches!(self.document.node(item).kind, NodeKind::ListItem { .. }) {
            return None;
        }

        let list = self.document.node(item).parent;

        if matches!(self.document.node(list).kind, NodeKind::List { ordered: true, .. }) {
            return None;
        }

        Some(self.list_bullet[usize::from(self.document.node(list).depth)])
    }

    fn list_enter(&mut self, index: u32, depth: usize, style: ListStyle) {
        assert!(depth < SEGMENT_COUNT_MAX as usize);
        assert!(index < self.document.node_count());
        assert!(usize::from(self.document.node(index).depth) == depth);

        assert!(
            NodeKind::List { ordered: style.ordered, start: style.start, tight: style.tight }
                == self.document.node(index).kind
        );

        self.list_index[depth] = style.start.min(LIST_NUMBER_MAX);
        self.list_bullet[depth] = self.list_bullet_pick(index, depth, style.ordered);
        self.list_tight[depth] = style.tight && !self.list_needs_blank(index);

        assert!(self.list_bullet[depth] != 0);
    }

    fn list_item_enter(&mut self, index: u32, task: TaskState) {
        assert!(index < self.document.node_count());
        assert!(self.document.node(index).kind == NodeKind::ListItem { task });

        let node = *self.document.node(index);
        let list_depth = usize::from(self.document.node(node.parent).depth);

        let ordered =
            matches!(self.document.node(node.parent).kind, NodeKind::List { ordered: true, .. });

        let bullet = self.list_bullet[list_depth];

        assert!(bullet != 0);

        let mut marker = [0u8; LIST_MARKER_BYTES_MAX as usize];
        let mut marker_length = 0usize;

        if ordered {
            let mut digits = [0u8; DECIMAL_DIGIT_COUNT_MAX as usize];
            let digits_length = decimal_format_u32(self.list_index[list_depth], &mut digits);

            marker[..digits_length].copy_from_slice(&digits[..digits_length]);
            marker_length = digits_length;
            self.list_index[list_depth] = (self.list_index[list_depth] + 1).min(LIST_NUMBER_MAX);
        }

        marker[marker_length] = bullet;
        marker[marker_length + 1] = b' ';
        marker_length += 2;

        let task_marker: &[u8] = match task {
            TaskState::None => b"",
            TaskState::Unchecked => b"[ ] ",
            TaskState::Checked => b"[x] ",
        };

        marker[marker_length..marker_length + task_marker.len()].copy_from_slice(task_marker);
        marker_length += task_marker.len();

        self.segment_push(&marker[..marker_length], true, marker_length - task_marker.len());
    }

    fn block_separate(&mut self, depth: usize) -> Result<()> {
        assert!(depth < SEGMENT_COUNT_MAX as usize);
        assert!(self.open_count == 0);

        if self.block_count[depth] > 0 {
            self.line_blank()?;
        }

        Ok(())
    }

    fn segment_push(&mut self, bytes: &[u8], marker_pending: bool, settled_length: usize) {
        assert!(self.segment_count < SEGMENT_COUNT_MAX);
        assert!(self.prefix_length as usize + bytes.len() <= PREFIX_BYTES_MAX);
        assert!(settled_length <= bytes.len());

        let start = self.prefix_length as usize;

        self.prefix[start..start + bytes.len()].copy_from_slice(bytes);
        self.prefix_length += u32_from_usize(bytes.len());

        self.segments[self.segment_count as usize] = PrefixSegment {
            length: u16_from_usize(bytes.len()),
            marker_pending,
            settled_length: u16_from_usize(settled_length),
            start: u16_from_usize(start),
        };

        self.segment_count += 1;

        assert!(self.prefix_length as usize <= PREFIX_BYTES_MAX);
    }

    fn segment_pop(&mut self) {
        assert!(self.segment_count > 0);

        self.segment_count -= 1;
        self.prefix_length = u32::from(self.segments[self.segment_count as usize].start);

        assert!(self.prefix_length as usize <= PREFIX_BYTES_MAX);
    }

    fn line_begin(&mut self) -> Result<()> {
        assert!(self.prefix_length as usize <= PREFIX_BYTES_MAX);
        assert!(self.segment_count <= SEGMENT_COUNT_MAX);

        self.sink.write(&self.prefix[..self.prefix_length as usize])?;
        self.markers_settle();

        Ok(())
    }

    fn line_blank(&mut self) -> Result<()> {
        assert!(self.prefix_length as usize <= PREFIX_BYTES_MAX);
        assert!(self.open_count == 0);

        let end = self.prefix[..self.prefix_length as usize].trim_ascii_end().len();

        self.sink.write(&self.prefix[..end])?;
        self.sink.write(b"\n")?;
        self.markers_settle();

        Ok(())
    }

    fn markers_settle(&mut self) {
        assert!(self.segment_count <= SEGMENT_COUNT_MAX);

        for index in 0..self.segment_count as usize {
            let segment = self.segments[index];

            if !segment.marker_pending {
                continue;
            }

            let start = usize::from(segment.start);
            let length = usize::from(segment.length);
            let settled = usize::from(segment.settled_length);

            self.prefix[start..start + settled].fill(b' ');
            self.prefix.copy_within(start + length..self.prefix_length as usize, start + settled);
            self.prefix_length -= u32_from_usize(length - settled);
            self.segments[index].length = u16_from_usize(settled);
            self.segments[index].marker_pending = false;

            for later in &mut self.segments[index + 1..self.segment_count as usize] {
                later.start -= u16_from_usize(length - settled);
            }
        }

        assert!(
            self.segments[..self.segment_count as usize]
                .iter()
                .all(|segment| !segment.marker_pending)
        );
    }

    fn fence_length(&self, index: u32, fence: u8) -> u32 {
        assert!(index < self.document.node_count());
        assert!(fence == b'`' || fence == b'~');

        let mut fence_length = 3u32;
        let mut children = self.document.children(index);

        for _ in 0..self.document.node_count() {
            let Some(child) = children.next(self.document) else {
                break;
            };

            if let NodeKind::Text { text, .. } = self.document.node(child).kind {
                let run = byte_run_longest(self.document.span_bytes(text).iter().copied(), fence);
                fence_length = fence_length.max(run + 1);
            }
        }

        assert!(fence_length >= 3);

        fence_length
    }

    fn code_block(&mut self, index: u32, language: Span) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(language.end() <= self.document.text_length());

        let word = language_word(self.document.span_bytes(language));
        let fence = if word.contains(&b'`') { b'~' } else { b'`' };
        let fence_length = self.fence_length(index, fence);

        self.line_begin()?;
        self.sink.write_repeat(fence, fence_length)?;

        if word.first() == Some(&fence) {
            self.sink.write(b" ")?;
        }

        language_write(word, self.sink)?;
        self.sink.write(b"\n")?;

        let document = self.document;
        let mut children = document.children(index);

        for _ in 0..document.node_count() {
            let Some(child) = children.next(document) else {
                break;
            };

            if let NodeKind::Text { text, .. } = document.node(child).kind {
                self.code_lines(document.span_bytes(text))?;
            }
        }

        self.line_begin()?;
        self.sink.write_repeat(fence, fence_length)?;

        self.sink.write(b"\n")
    }

    fn code_lines(&mut self, text: &[u8]) -> Result<()> {
        assert!(self.open_count == 0);

        let before = self.sink.length();
        let mut start = 0usize;

        for _ in 0..=text.len() {
            let end = text[start..]
                .iter()
                .position(|&byte| byte == b'\n' || byte == b'\r')
                .map_or(text.len(), |offset| start + offset);

            self.line_begin()?;
            self.sink.write(&text[start..end])?;
            self.sink.write(b"\n")?;

            if end == text.len() {
                break;
            }

            let crlf = text[end] == b'\r' && text.get(end + 1) == Some(&b'\n');
            start = end + 1 + usize::from(crlf);
        }

        assert!(self.sink.length() > before);

        Ok(())
    }

    fn table(&mut self, index: u32) -> Result<()> {
        assert!(index < self.document.node_count());

        let document = self.document;

        let NodeKind::Table { column_count: declared } = document.node(index).kind else {
            unreachable!("table writer called on a non-table node");
        };

        let mut rows = document.children(index);
        let mut alignments = [Alignment::None; COLUMN_COUNT_MAX as usize];
        let column_count = declared.clamp(1, COLUMN_COUNT_MAX);

        assert!(column_count >= 1);

        for row_index in 0..document.node_count() {
            let Some(row) = rows.next(document) else {
                break;
            };

            let column = self.table_row(row, &mut alignments[..column_count as usize])?;

            for _ in column..column_count {
                self.sink.write(b"  |")?;
            }

            self.sink.write(b"\n")?;

            if row_index == 0 {
                self.table_delimiter_row(&alignments[..column_count as usize])?;
            }
        }

        Ok(())
    }

    fn table_row(&mut self, row: u32, alignments: &mut [Alignment]) -> Result<u32> {
        assert!(row < self.document.node_count());
        assert_ne!(alignments, []);
        assert!(alignments.len() <= COLUMN_COUNT_MAX as usize);

        let document = self.document;
        let width = u32_from_usize(alignments.len());
        let mut cells = document.children(row);
        let mut column = 0_u32;

        self.line_begin()?;
        self.sink.write(b"|")?;

        for _ in 0..document.node_count() {
            let Some(cell) = cells.next(document) else {
                break;
            };

            let NodeKind::TableCell { alignment, colspan, .. } = document.node(cell).kind else {
                continue;
            };

            if column == width {
                assert!(self.sink.written().ends_with(b" |"));

                self.sink.erase(self.sink.length() - 2..self.sink.length());
                self.spaces_trailing_trim();

                let occupied = self.sink.written().last() != Some(&b'|');

                self.sink.write(b" ")?;

                let content_start = self.sink.length();

                self.cell_content(cell)?;

                let separator_unused = occupied && self.sink.length() == content_start;

                if separator_unused {
                    self.sink.erase(content_start - 1..content_start);
                }

                self.sink.write(b" |")?;

                continue;
            }

            alignments[column as usize] = alignment;
            self.sink.write(b" ")?;
            self.cell_content(cell)?;
            self.sink.write(b" |")?;

            let span = colspan.max(1).min(width - column);

            for _ in 1..span {
                self.sink.write(b"  |")?;
            }

            column += span;
        }

        assert!(column <= width);

        Ok(column)
    }

    fn spaces_trailing_trim(&mut self) {
        let spaces = self.sink.written().iter().rev().take_while(|&&byte| byte == b' ').count();
        let spaces_length = u32_from_usize(spaces);

        self.sink.erase(self.sink.length() - spaces_length..self.sink.length());

        assert!(self.sink.written().last() != Some(&b' '));
    }

    fn table_delimiter_row(&mut self, alignments: &[Alignment]) -> Result<()> {
        assert_ne!(alignments, []);
        assert!(alignments.len() <= COLUMN_COUNT_MAX as usize);

        self.line_begin()?;
        self.sink.write(b"|")?;

        for &alignment in alignments {
            let cell: &[u8] = match alignment {
                Alignment::None => b" --- |",
                Alignment::Left => b" :-- |",
                Alignment::Center => b" :-: |",
                Alignment::Right => b" --: |",
            };

            self.sink.write(cell)?;
        }

        self.sink.write(b"\n")
    }

    fn cell_content(&mut self, cell: u32) -> Result<()> {
        assert!(cell < self.document.node_count());
        assert!(matches!(self.document.node(cell).kind, NodeKind::TableCell { .. }));

        self.block_start = true;
        self.cell_current = cell;
        self.closed_count = 0;
        self.closed_last = None;
        self.code_group = None;
        let document = self.document;
        let mut walk = Walk::new(document, cell);
        let mut block_index = 0u32;

        for _ in 0..document.node_count() * 2 {
            let Some(event) = walk.next(document) else {
                break;
            };

            let WalkEvent::Enter(child) = event else {
                continue;
            };

            if child == cell {
                continue;
            }

            let kind = document.node(child).kind;

            if kind.is_inline() {
                self.inline_node(child, TextContext::CELL)?;

                continue;
            }

            let text_block = matches!(
                kind,
                NodeKind::CodeBlock { .. } | NodeKind::Heading { .. } | NodeKind::Paragraph,
            );

            if !text_block {
                continue;
            }

            if block_index > 0 {
                self.whitespace_note(b" ")?;
            }

            block_index += 1;
        }

        self.inline_finish()?;
        self.cell_current = NODE_NONE;

        Ok(())
    }

    fn inline_children(&mut self, parent: u32) -> Result<()> {
        assert!(parent < self.document.node_count());
        assert!(self.open_count == 0);

        self.block_start = true;
        self.closed_count = 0;
        self.closed_last = None;
        self.code_group = None;
        self.line_first = None;
        let document = self.document;

        let context = if matches!(document.node(parent).kind, NodeKind::Heading { .. }) {
            TextContext::HEADING
        } else {
            TextContext::PARAGRAPH
        };

        let content_last = self.inline_content_last(parent);
        let mut children = document.children(parent);

        for _ in 0..document.node_count() {
            let Some(child) = children.next(document) else {
                break;
            };

            let trailing_break =
                document.node(child).kind == NodeKind::HardBreak && child > content_last;

            if !trailing_break {
                self.inline_node(child, context)?;
            }
        }

        self.inline_finish()
    }

    fn inline_content_last(&self, parent: u32) -> u32 {
        assert!(parent < self.document.node_count());

        let document = self.document;
        let mut children = document.children(parent);
        let mut content_last = NODE_NONE;

        for _ in 0..document.node_count() {
            let Some(child) = children.next(document) else {
                break;
            };

            if !self.inline_is_blank(child) {
                content_last = child;
            }
        }

        content_last
    }

    fn inline_node(&mut self, index: u32, context: TextContext) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(self.document.node(index).kind.is_inline());
        assert!((context.block == TextBlock::Cell) == (self.cell_current != NODE_NONE));

        if self.code_skip_count > 0 {
            self.code_skip_count -= 1;

            return Ok(());
        }

        let before = self.sink.length();
        let kind = self.document.node(index).kind;
        let code = matches!(kind, NodeKind::Text { marks, .. } if marks.contains(Marks::CODE));

        self.inline_node_write(index, context)?;

        let group_broken = !code && self.sink.length() != before;

        if group_broken {
            self.code_group = None;
        }

        Ok(())
    }

    fn image(&mut self, node: u32) -> Result<()> {
        assert!(node < self.document.node_count());

        let document = self.document;

        let NodeKind::Image { alternative, href, url } = document.node(node).kind else {
            unreachable!("node {node} is not an image");
        };

        let open = &self.open_marks[..self.open_count as usize];
        let link = open.iter().position(|mark| mark.is_link());

        assert!(alternative.end() <= document.text_length());
        assert!(url.end() <= document.text_length());
        assert!(href.end() <= document.text_length());

        let written_space = self.sink.written().last() == Some(&b' ');
        let pending_inside = self.whitespace_pending_length > 0 && !written_space;

        if let Some(index) = link.filter(|_| pending_inside) {
            let OpenMark::Link(link_href) = open[index] else {
                unreachable!("position found a link");
            };

            self.marks_transition(MarksTarget::of(marks_of(&open[..index]), link_href))?;
            self.whitespace_flush()?;
        }

        self.marks_close_all()?;
        self.whitespace_flush()?;
        self.block_start = false;

        if href != Span::EMPTY {
            self.sink.write(b"[")?;
        }

        self.sink.write(b"![")?;
        text_escape(document.span_bytes(alternative), self.sink, TextContext::CELL)?;
        self.sink.write(b"](")?;
        url_escape(document.span_bytes(url), self.sink)?;
        self.sink.write(b")")?;

        if href == Span::EMPTY {
            return Ok(());
        }

        self.sink.write(b"](")?;
        url_escape(document.span_bytes(href), self.sink)?;

        self.sink.write(b")")
    }

    fn html_following(&self, index: u32, link: Option<Span>) -> (Option<(u32, Marks, Span)>, bool) {
        assert!(index < self.document.node_count());
        assert!(matches!(self.document.node(index).kind, NodeKind::HTMLInline { .. }));
        assert!(link.is_none_or(|href| href != Span::EMPTY));

        let document = self.document;
        let mut node = document.node(index).sibling_next;
        let mut link_broken = false;

        for _ in 0..document.node_count() {
            if node == NODE_NONE {
                break;
            }

            match document.node(node).kind {
                NodeKind::HTMLInline { .. } => node = document.node(node).sibling_next,
                NodeKind::HardBreak if self.break_is_space(node) => {
                    link_broken = true;
                    node = document.node(node).sibling_next;
                }
                NodeKind::Text { href, marks, text } => {
                    let bytes = document.span_bytes(text);

                    if whitespace_leading_length(bytes) < bytes.len() {
                        let marks = self.marks_buried_strip(node, marks, href);

                        return (Some((node, marks.without(Marks::CODE), href)), link_broken);
                    }

                    link_broken |= link != Some(href);
                    node = document.node(node).sibling_next;
                }
                NodeKind::BlockQuote
                | NodeKind::CodeBlock { .. }
                | NodeKind::Document
                | NodeKind::HardBreak
                | NodeKind::Heading { .. }
                | NodeKind::HTMLBlock { .. }
                | NodeKind::Image { .. }
                | NodeKind::List { .. }
                | NodeKind::ListItem { .. }
                | NodeKind::Paragraph
                | NodeKind::Table { .. }
                | NodeKind::TableCell { .. }
                | NodeKind::TableRow { .. }
                | NodeKind::ThematicBreak
                | NodeKind::Unused => break,
            }
        }

        assert!(node == NODE_NONE || node < document.node_count());

        (None, link_broken)
    }

    fn html_marks_close(&mut self, index: u32) -> Result<()> {
        let document = self.document;
        let open = &self.open_marks[..self.open_count as usize];

        let link = open
            .iter()
            .find_map(|&mark| if let OpenMark::Link(href) = mark { Some(href) } else { None });

        assert!(matches!(document.node(index).kind, NodeKind::HTMLInline { .. }));

        if open.is_empty() {
            return Ok(());
        }

        let (following, link_broken) = self.html_following(index, link);

        let Some((next, marks, href)) = following else {
            return self.marks_transition(MarksTarget::of(self.marks_open(), Span::EMPTY));
        };

        let wanted = open
            .iter()
            .filter(|&&mark| mark.wanted(marks, href) && !self.tail_unclosable(next, mark))
            .fold(Marks::NONE, |wanted, &mark| wanted.union(marks_of(&[mark])));

        let outer_kept = open
            .iter()
            .position(|mark| mark.is_link())
            .is_some_and(|link_index| wanted.contains(marks_of(&open[..link_index])));

        let link_survives = link == Some(href) && !link_broken && outer_kept;
        let kept = if link_survives { href } else { Span::EMPTY };

        self.marks_transition(MarksTarget::of(wanted, kept))
    }

    fn inline_node_write(&mut self, index: u32, context: TextContext) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(self.document.node(index).kind.is_inline());
        assert!((context.block == TextBlock::Cell) == (self.cell_current != NODE_NONE));

        self.inline_current = index;

        let document = self.document;

        match document.node(index).kind {
            NodeKind::Text { href, marks, text } => {
                let marks = self.marks_buried_strip(index, marks, href);

                self.text(document.span_bytes(text), marks, href, context)
            }
            NodeKind::HardBreak => {
                if context.block != TextBlock::Paragraph {
                    return self.whitespace_note(b" ");
                }

                self.marks_close_all()?;
                self.whitespace_settle()?;
                self.block_start = true;
                self.line_first = None;
                self.sink.write(b"\\\n")?;

                self.line_begin()
            }
            NodeKind::HTMLInline { text } => {
                let html = document.span_bytes(text);

                if self.html_inline_opens_block(index, html, context) {
                    return self.html_inline_as_text(html, context);
                }

                self.html_marks_close(index)?;
                self.whitespace_flush()?;
                self.block_start = false;

                for &byte in document.span_bytes(text) {
                    let line_ending = matches!(byte, b'\n' | b'\r');

                    self.sink.write_byte(if line_ending { b' ' } else { byte })?;
                }

                Ok(())
            }
            NodeKind::Image { .. } => self.image(index),

            NodeKind::Document
            | NodeKind::Paragraph
            | NodeKind::Heading { .. }
            | NodeKind::BlockQuote
            | NodeKind::List { .. }
            | NodeKind::ListItem { .. }
            | NodeKind::CodeBlock { .. }
            | NodeKind::ThematicBreak
            | NodeKind::Table { .. }
            | NodeKind::TableRow { .. }
            | NodeKind::TableCell { .. }
            | NodeKind::HTMLBlock { .. } => Ok(()),
            NodeKind::Unused => unreachable!("unused node reached by walk"),
        }
    }

    fn html_inline_opens_block(&self, index: u32, html: &[u8], context: TextContext) -> bool {
        assert!(index < self.document.node_count());
        assert!(self.document.node(index).kind.is_inline());
        assert!((context.block == TextBlock::Cell) == (self.cell_current != NODE_NONE));

        if context.block != TextBlock::Paragraph {
            return false;
        }

        if !self.block_start {
            return false;
        }

        let document = self.document;
        let parent = document.node(index).parent;
        let mut children = document.children(parent);
        let mut after_break = false;

        for _ in 0..document.node_count() {
            let Some(child) = children.next(document) else {
                break;
            };

            if child == index {
                break;
            }

            after_break |= document.node(child).kind == NodeKind::HardBreak;
        }

        let mut next = document.node(index).sibling_next;

        for _ in 0..document.node_count() {
            let NodeKind::Text { text, .. } = document.node(next).kind else {
                break;
            };

            let bytes = document.span_bytes(text);

            if whitespace_leading_length(bytes) < bytes.len() {
                break;
            }

            next = document.node(next).sibling_next;
        }

        let line_ends = next == NODE_NONE || document.node(next).kind == NodeKind::HardBreak;

        html_block_kind(html, after_break || !line_ends).is_some()
    }

    fn html_inline_as_text(&mut self, html: &[u8], context: TextContext) -> Result<()> {
        assert!(context.block == TextBlock::Paragraph);

        let mut start = 0usize;

        for _ in 0..=html.len() {
            let end = html[start..]
                .iter()
                .position(|&byte| matches!(byte, b'\n' | b'\r'))
                .map_or(html.len(), |offset| start + offset);

            let line_end = (end + 1).min(html.len());

            self.text(&html[start..line_end], Marks::NONE, Span::EMPTY, context)?;

            if end == html.len() {
                break;
            }

            start = line_end;
        }

        assert!(start <= html.len());

        Ok(())
    }

    fn inline_finish(&mut self) -> Result<()> {
        self.marks_close_all()?;
        self.whitespace_settle()?;

        assert!(self.open_count == 0);
        assert!(self.whitespace_pending_length == 0);

        Ok(())
    }

    fn text_blank(&mut self, text: &[u8], marks: Marks, href: Span) -> Result<()> {
        assert!(whitespace_leading_length(text) == text.len());
        assert!(!marks.contains(Marks::CODE));
        assert!(href.end() <= self.document.text_length());

        let link_filled = self.open_marks[..self.open_count as usize]
            .iter()
            .position(|&mark| mark == OpenMark::Link(href))
            .is_some_and(|index| !self.link_blank(index));

        let open = &self.open_marks[..self.open_count as usize];
        let link_open = open.contains(&OpenMark::Link(href));

        if href == Span::EMPTY {
            let interrupted = open.iter().any(|&mark| {
                let OpenMark::Link(open_href) = mark else {
                    return false;
                };

                open_href != href && self.link_continues(open_href)
            });

            if interrupted {
                let marks_open = self.marks_open();
                let kept = marks_open.without(marks_open.without(marks));

                self.marks_transition(MarksTarget::of(kept, href))?;
            }

            return self.whitespace_note(text);
        }

        let last = self.inline_rest_blank(self.inline_current);
        let next = self.document.node(self.inline_current).sibling_next;

        let text_next =
            next != NODE_NONE && matches!(self.document.node(next).kind, NodeKind::Text { .. });

        let link_holds_blank = link_filled && (self.link_kept(href) || last || !text_next);

        if link_holds_blank {
            if self.whitespace_pending_length == 0 {
                if self.sink.written().last() == Some(&b' ') {
                    return Ok(());
                }
            }

            return self.whitespace_note(text);
        }

        self.link_blank_open(marks, href)?;

        if text.is_empty() {
            return Ok(());
        }

        if link_open {
            if self.sink.written().last() == Some(&b' ') {
                return Ok(());
            }
        }

        self.whitespace_note(text)?;
        self.whitespace_flush()?;

        assert!(self.whitespace_pending_length == 0);

        Ok(())
    }

    fn link_kept(&self, href: Span) -> bool {
        assert!(href != Span::EMPTY);

        let document = self.document;
        let open = &self.open_marks[..self.open_count as usize];
        let mut next = document.node(self.inline_current).sibling_next;
        let mut immediate: Option<bool> = None;

        let Some(index) = open.iter().position(|&mark| mark == OpenMark::Link(href)) else {
            return false;
        };

        for _ in 0..document.node_count() {
            if next == NODE_NONE {
                break;
            }

            let NodeKind::Text { href: href_next, marks, text } = document.node(next).kind else {
                break;
            };

            let marks = self.marks_buried_strip(next, marks, href_next);
            let bytes = document.span_bytes(text);
            let kept = marks.without(Marks::CODE).contains(marks_of(&open[..index]));

            if href_next != href {
                break;
            }

            if whitespace_leading_length(bytes) < bytes.len() {
                return kept;
            }

            immediate.get_or_insert(kept);
            next = document.node(next).sibling_next;
        }

        assert!(immediate.is_none() || next != document.node(self.inline_current).sibling_next);

        immediate.unwrap_or(false)
    }

    fn inline_rest_blank(&self, node: u32) -> bool {
        assert!(node < self.document.node_count());

        let document = self.document;
        let mut next = document.node(node).sibling_next;

        for _ in 0..document.node_count() {
            if next == NODE_NONE {
                return true;
            }

            match document.node(next).kind {
                NodeKind::HardBreak => return true,
                NodeKind::Text { text, .. } => {
                    let bytes = document.span_bytes(text);

                    if whitespace_leading_length(bytes) < bytes.len() {
                        return false;
                    }
                }
                NodeKind::BlockQuote
                | NodeKind::CodeBlock { .. }
                | NodeKind::Document
                | NodeKind::Heading { .. }
                | NodeKind::HTMLBlock { .. }
                | NodeKind::HTMLInline { .. }
                | NodeKind::Image { .. }
                | NodeKind::List { .. }
                | NodeKind::ListItem { .. }
                | NodeKind::Paragraph
                | NodeKind::Table { .. }
                | NodeKind::TableCell { .. }
                | NodeKind::TableRow { .. }
                | NodeKind::ThematicBreak
                | NodeKind::Unused => return false,
            }

            next = document.node(next).sibling_next;
        }

        assert!(next == NODE_NONE || next < document.node_count());

        false
    }

    fn link_continues(&self, href: Span) -> bool {
        let document = self.document;
        let next = document.node(self.inline_current).sibling_next;

        assert!(href != Span::EMPTY);

        if next == NODE_NONE {
            return false;
        }

        assert!(next < document.node_count());

        let kind = document.node(next).kind;

        matches!(kind, NodeKind::Text { href: href_next, .. } if href_next == href)
    }

    fn text(&mut self, text: &[u8], marks: Marks, href: Span, context: TextContext) -> Result<()> {
        assert!(href.end() <= self.document.text_length());
        assert!(self.open_count <= OPEN_MARK_COUNT_MAX);
        assert!((context.block == TextBlock::Cell) == (self.cell_current != NODE_NONE));

        assert!(
            !marks.contains(Marks::CODE) || text_bytes(self.document, self.inline_current) == text
        );

        if marks.contains(Marks::CODE) {
            return self.code_text(text, marks, href, context.block == TextBlock::Cell);
        }

        let leading = whitespace_leading_length(text);

        if leading == text.len() {
            return self.text_blank(text, marks, href);
        }

        let trailing = whitespace_trailing_length(&text[leading..]);
        let core = &text[leading..text.len() - trailing];

        assert_ne!(core, []);

        self.text_leading(&text[..leading], marks, href)?;

        let punctuation = self.opener_blocked_length(core, marks, href) as usize;

        if punctuation > 0 {
            let marks_open = self.marks_open();

            let following = core
                .get(punctuation)
                .copied()
                .or_else(|| if trailing > 0 { Some(b' ') } else { self.sibling_first_byte() });

            let lookahead = self.lookahead(&text[leading + punctuation..]);

            self.text_core(
                &core[..punctuation],
                marks_open,
                href,
                TextContext { following, lookahead, ..context },
            )?;
        }

        let rest = &core[punctuation..];
        let rest_leading = whitespace_leading_length(rest);

        self.whitespace_note(&rest[..rest_leading])?;

        if rest_leading < rest.len() {
            let following = if trailing > 0 { Some(b' ') } else { self.sibling_first_byte() };
            let lookahead = self.lookahead(&text[text.len() - trailing..]);

            self.text_core(
                &rest[rest_leading..],
                marks,
                href,
                TextContext { following, lookahead, ..context },
            )?;
        }

        self.text_trailing(&text[text.len() - trailing..], href)
    }

    fn text_leading(&mut self, leading: &[u8], marks: Marks, href: Span) -> Result<()> {
        assert!(whitespace_leading_length(leading) == leading.len());
        assert!(!marks.contains(Marks::CODE));
        assert!(href.end() <= self.document.text_length());

        if leading.is_empty() {
            return self.whitespace_note(leading);
        }

        if href == Span::EMPTY {
            return self.whitespace_note(leading);
        }

        if self.open_marks[..self.open_count as usize].contains(&OpenMark::Link(href)) {
            return self.whitespace_note(leading);
        }

        self.link_blank_open(marks, href)?;
        self.whitespace_note(leading)?;

        self.whitespace_flush()
    }

    fn text_trailing(&mut self, trailing: &[u8], href: Span) -> Result<()> {
        assert!(whitespace_leading_length(trailing) == trailing.len());
        assert!(href.end() <= self.document.text_length());

        self.whitespace_note(trailing)?;

        if trailing.is_empty() {
            return Ok(());
        }

        if href == Span::EMPTY {
            return Ok(());
        }

        let document = self.document;
        let next = document.node(self.inline_current).sibling_next;
        let open = &self.open_marks[..self.open_count as usize];

        assert!(self.whitespace_pending_length > 0);

        let Some(index) = open.iter().position(|&mark| mark == OpenMark::Link(href)) else {
            return Ok(());
        };

        if next == NODE_NONE {
            return Ok(());
        }

        if self.inline_rest_blank(self.inline_current) {
            return Ok(());
        }

        let NodeKind::Text { href: href_next, .. } = document.node(next).kind else {
            return Ok(());
        };

        if href_next == href {
            if self.link_kept(href) {
                return Ok(());
            }
        }

        self.marks_transition(MarksTarget::of(marks_of(&open[..index]), href))?;

        self.whitespace_flush()
    }

    fn tail_detached(&self, tail_start: u32) -> bool {
        let open = &self.open_marks[..self.open_count as usize];
        let written = self.sink.written();

        assert!(tail_start <= self.sink.length());

        let before = tail_start.checked_sub(1).map(|index| written[index as usize]);

        let adjacent = open
            .iter()
            .zip(&self.open_offsets)
            .any(|(mark, &offset)| offset + u32_from_usize(mark.delimiter().len()) >= tail_start);

        before.is_some_and(|byte| !byte.is_ascii_whitespace()) && !adjacent
    }

    fn text_core(
        &mut self,
        core: &[u8],
        marks: Marks,
        href: Span,
        context: TextContext,
    ) -> Result<()> {
        assert_ne!(core, []);
        assert!(whitespace_leading_length(core) == 0);
        assert!(!marks.contains(Marks::CODE));
        assert!(href.end() <= self.document.text_length());
        assert!((context.block == TextBlock::Cell) == (self.cell_current != NODE_NONE));

        let word_follows = self.whitespace_pending_length == 0
            && char_after(core, 0).is_some_and(|first| !is_punctuation_char(first));

        let word_next = word_follows.then_some(context.block);
        let line_start = self.block_start && context.block != TextBlock::Cell;

        if line_start {
            self.line_first = Some(self.sink.length());
        }

        self.core_first = core.first().copied();
        self.marks_transition(MarksTarget { href, marks, word_next })?;
        self.core_first = None;
        self.whitespace_flush()?;

        let in_link = href != Span::EMPTY;
        let context = TextContext { in_link, line_first: self.line_first, line_start, ..context };
        let split = core.len() - punctuation_trailing_length(core);

        text_escape_range(core, 0..split, self.sink, context)?;

        let tail_start = self.sink.length();

        text_escape_range(core, split..core.len(), self.sink, context)?;

        let tail = split < core.len()
            && if split > 0 {
                whitespace_trailing_length(&core[..split]) == 0
            } else {
                self.tail_detached(tail_start)
            };

        self.punctuation_tail = tail.then_some((tail_start, self.sink.length()));
        self.block_start = false;

        Ok(())
    }

    fn link_blank_open(&mut self, marks: Marks, href: Span) -> Result<()> {
        assert!(!marks.contains(Marks::CODE));
        assert!(href != Span::EMPTY);

        let open = &self.open_marks[..self.open_count as usize];
        let persisting = self.marks_persisting();
        let link_index = open.iter().position(|&mark| mark == OpenMark::Link(href));
        let outer = link_index.unwrap_or(0);

        let wanted_prefix = outer
            + open[outer..]
                .iter()
                .take_while(|&&mark| mark.wanted(marks.union(persisting), href))
                .count();

        let link_end = link_index.map_or(open.len(), |index| {
            let inner = &open[index + 1..];

            index
                + 1
                + inner.iter().take_while(|&&mark| persisting.contains(marks_of(&[mark]))).count()
        });

        let prefix =
            wanted_prefix.max(outer).min(self.link_enclosed_first(href) as usize).min(link_end);

        let kept = marks_of(&open[..prefix]);

        assert!(marks.union(persisting).union(marks_of(&open[..outer])).contains(kept));

        self.marks_transition(MarksTarget::of(kept, href))?;
        self.block_start = false;

        Ok(())
    }

    fn candidates_persistence(&self, candidates: &[Option<OpenMark>; 4]) -> [u32; 4] {
        let open = &self.open_marks[..self.open_count as usize];
        let nesting_limit =
            open.iter().map(|&mark| self.mark_persistence(mark)).min().unwrap_or(u32::MAX);

        let link_blocks = self.whitespace_pending_length == 0 && self.word_before_is();
        let link_limit = candidates[0]
            .filter(|link| link_blocks && !open.contains(link))
            .map_or(u32::MAX, |link| self.mark_persistence(link));

        let persistence = candidates.map(|mark| {
            mark.map_or(0, |mark| {
                let run = self.mark_persistence(mark);

                if open.contains(&mark) {
                    run
                } else if mark.is_link() {
                    run.min(nesting_limit)
                } else {
                    run.min(nesting_limit).min(link_limit)
                }
            })
        });

        assert!(candidates[0].is_none_or(OpenMark::is_link));
        assert!(persistence.iter().zip(candidates).all(|(&run, mark)| mark.is_some() || run == 0));

        persistence
    }

    fn word_before_is(&self) -> bool {
        let written = self.sink.written();

        assert!(written.len() <= self.sink.length() as usize);

        char_before(written, written.len()).is_some_and(|character| {
            !is_unicode_whitespace(character) && !is_punctuation_char(character)
        })
    }

    fn marks_persisting(&self) -> Marks {
        let open = &self.open_marks[..self.open_count as usize];
        let mut limit = u32::MAX;
        let mut persisting = Marks::NONE;

        for &mark in open {
            limit = limit.min(self.mark_persistence(mark));

            if !mark.is_link() {
                if limit > 0 {
                    persisting = persisting.union(marks_of(&[mark]));
                }
            }
        }

        assert!(open.len() <= OPEN_MARK_COUNT_MAX as usize);
        assert!(self.marks_open().contains(persisting));

        persisting
    }

    fn marks_open(&self) -> Marks {
        assert!(self.open_count <= OPEN_MARK_COUNT_MAX);

        marks_of(&self.open_marks[..self.open_count as usize])
    }

    fn opener_blocked_length(&self, core: &[u8], marks: Marks, href: Span) -> u32 {
        assert_ne!(core, []);
        assert!(!marks.contains(Marks::CODE) || core == b"`");
        assert!(href.end() <= self.document.text_length());
        assert!(self.open_count <= OPEN_MARK_COUNT_MAX);

        let wanted = marks.without(Marks::CODE);
        let open = &self.open_marks[..self.open_count as usize];
        let closing = open.iter().any(|mark| !mark.wanted(wanted, href));
        let opening = wanted != self.marks_open();
        let link_opening = href != Span::EMPTY && !open.contains(&OpenMark::Link(href));

        if closing {
            return 0;
        }

        if !opening {
            return 0;
        }

        if link_opening {
            return 0;
        }

        if self.whitespace_pending_length > 0 {
            return 0;
        }

        if self.block_start {
            return 0;
        }

        let written = self.sink.written();
        let previous = char_before(written, written.len());

        let word_previous = previous.is_some_and(|candidate| {
            !is_unicode_whitespace(candidate) && !is_punctuation_char(candidate)
        });

        if !word_previous {
            return 0;
        }

        let mut length = 0usize;

        for _ in 0..core.len() {
            let Some(character) =
                char_after(core, length).filter(|&candidate| is_punctuation_char(candidate))
            else {
                break;
            };

            length += character.len_utf8();
        }

        assert!(length <= core.len());

        u32_from_usize(length)
    }

    fn code_text(&mut self, text: &[u8], marks: Marks, href: Span, in_table: bool) -> Result<()> {
        assert!(marks.contains(Marks::CODE));
        assert!(href.end() <= self.document.text_length());

        let blocked = self.opener_blocked_length(b"`", marks, href) > 0;
        let marks = if blocked { self.marks_open() } else { marks.without(Marks::CODE) };
        let before = self.sink.length();

        self.marks_transition(MarksTarget::of(marks, href))?;
        self.whitespace_flush()?;

        let group_broken =
            self.sink.length() != before || self.sink.written().last() != Some(&b'`');

        if group_broken {
            self.code_group = None;
        }

        let document = self.document;
        let first = self.inline_current;
        let count = self.code_run_count();

        assert!(count >= 1);
        assert!(text_bytes(document, first) == text);

        let adjacent = self.code_group.filter(|group| group.end == self.sink.length());

        let (group_first, group_distance) = match adjacent {
            Some(group) => {
                self.sink.erase(group.start..group.end);

                (group.first, self.code_group_distance(group, first))
            }
            None => (first, 0),
        };

        let group_count = group_distance + count;
        let start = self.sink.length();

        code_span_write(self.sink, in_table, move || {
            successors(Some(group_first), move |&node| Some(document.node(node).sibling_next))
                .take(group_count as usize)
                .flat_map(move |node| text_bytes(document, node).iter().copied())
        })?;

        self.code_group = Some(CodeGroup { end: self.sink.length(), first: group_first, start });
        self.code_skip_count = count - 1;
        self.block_start = false;

        Ok(())
    }

    fn code_group_distance(&self, group: CodeGroup, node: u32) -> u32 {
        assert!(group.first < self.document.node_count());
        assert!(node < self.document.node_count());

        let document = self.document;
        let mut sibling = group.first;
        let mut distance = 0u32;

        for _ in 0..document.node_count() {
            if sibling == node {
                break;
            }

            assert!(sibling != NODE_NONE);

            sibling = document.node(sibling).sibling_next;
            distance += 1;
        }

        assert!(sibling == node);
        assert!(distance < document.node_count());

        distance
    }

    fn code_junction_merge(&mut self, gap: u32) -> Result<()> {
        assert!(gap <= self.sink.length());

        let written = self.sink.written();
        let at = gap as usize;

        let junction = at > 0
            && written.get(at) == Some(&b'`')
            && written[at - 1] == b'`'
            && backslash_run_before(written, at - 1).is_multiple_of(2);

        if !junction {
            return Ok(());
        }

        let first = code_span_before(written, at);
        let second = code_span_after(written, at);
        let content_first = code_span_content(written, &first);
        let content_second = code_span_content(written, &second);

        let delimiters = code_span_delimiters(|| {
            written[content_first.clone()].iter().chain(&written[content_second.clone()]).copied()
        });

        let length_old = u32_from_usize(second.end - first.start);
        let before = self.sink.length();
        let head = range_from_usize(&(first.start..content_first.start));
        let middle = range_from_usize(&(content_first.end..content_second.start));
        let tail = range_from_usize(&(content_second.end..second.end));

        self.sink_replace(tail, delimiters, false)?;
        self.sink.erase(middle);
        self.sink_replace(head, delimiters, true)?;

        let length_new = length_old + self.sink.length() - before;

        self.code_group = None;

        self.offsets_shift(|offset| {
            if offset <= gap {
                return offset;
            }

            assert!(offset + length_new >= length_old);

            offset + length_new - length_old
        });

        Ok(())
    }

    fn sink_replace(
        &mut self,
        range: Range<u32>,
        delimiters: CodeDelimiters,
        opener: bool,
    ) -> Result<()> {
        assert!(range.start <= range.end);
        assert!(range.end <= self.sink.length());
        assert!(delimiters.fence_length >= 1);

        let inserted = delimiters.fence_length + u32::from(delimiters.pad);
        let start = range.start;

        self.sink.erase(range);

        if opener {
            self.sink.write_repeat(b'`', delimiters.fence_length)?;
        }

        if delimiters.pad {
            self.sink.write(b" ")?;
        }

        if !opener {
            self.sink.write_repeat(b'`', delimiters.fence_length)?;
        }

        self.sink.tail_rotate(start..self.sink.length() - inserted);

        assert!(self.sink.length() >= inserted);

        Ok(())
    }

    fn offsets_shift(&mut self, shift: impl Fn(u32) -> u32) {
        self.closed_shift(&shift);

        for index in 0..self.open_count as usize {
            self.open_offsets[index] = shift(self.open_offsets[index]);

            if let Guard::Closed { closer, delimiter } = self.open_guards[index] {
                self.open_guards[index] = Guard::Closed { closer: shift(closer), delimiter };
            }
        }

        assert!(self.open_count <= OPEN_MARK_COUNT_MAX);
    }

    fn code_run_count(&self) -> u32 {
        let document = self.document;
        let first = document.node(self.inline_current);

        let NodeKind::Text { href, marks, .. } = first.kind else {
            return 1;
        };

        let marks = self.marks_buried_strip(self.inline_current, marks, href);
        let mut node = first.sibling_next;
        let mut count = 1u32;

        for _ in 0..document.node_count() {
            if node == NODE_NONE {
                break;
            }

            let NodeKind::Text { href: href_next, marks: marks_next, .. } =
                document.node(node).kind
            else {
                break;
            };

            let marks_next = self.marks_buried_strip(node, marks_next, href_next);
            let same_link = document.span_bytes(href_next) == document.span_bytes(href);

            if marks_next != marks {
                break;
            }

            if !same_link {
                break;
            }

            count += 1;
            node = document.node(node).sibling_next;
        }

        assert!(marks.contains(Marks::CODE));
        assert!(count <= document.node_count());

        count
    }

    fn whitespace_note(&mut self, whitespace: &[u8]) -> Result<()> {
        assert!(self.whitespace_pending_length <= WHITESPACE_PENDING_BYTES_MAX);
        assert!(whitespace_leading_length(whitespace) == whitespace.len());

        for &byte in whitespace {
            let length = self.whitespace_pending_length as usize;

            assert!(byte.is_ascii_whitespace() || !byte.is_ascii());

            if byte.is_ascii() {
                let line_leading = self.block_start && length == 0;
                let collapsed = length > 0 && self.whitespace_pending[length - 1] == b' ';

                if line_leading {
                    continue;
                }

                if collapsed {
                    continue;
                }
            }

            if length == WHITESPACE_PENDING_BYTES_MAX as usize {
                self.marks_close_all()?;
                self.whitespace_flush()?;
                self.block_start = false;
            }

            let slot = self.whitespace_pending_length as usize;
            self.whitespace_pending[slot] = if byte.is_ascii() { b' ' } else { byte };
            self.whitespace_pending_length += 1;
        }

        assert!(self.whitespace_pending_length <= WHITESPACE_PENDING_BYTES_MAX);

        Ok(())
    }

    fn marks_transition(&mut self, target: MarksTarget) -> Result<()> {
        assert!(!target.marks.contains(Marks::CODE));
        assert!(target.href.end() <= self.document.text_length());
        assert!(target.word_next.is_none_or(|_| self.core_first.is_some()));
        assert!(self.open_count <= OPEN_MARK_COUNT_MAX);

        let MarksTarget { href, marks, word_next } = target;
        let wanted = marks.without(Marks::CODE);

        let unwanted = self.open_marks[..self.open_count as usize]
            .iter()
            .enumerate()
            .position(|(index, mark)| !mark.wanted(wanted, href) || self.link_blank(index))
            .map_or(self.open_count, u32_from_usize);

        let keep = unwanted.min(self.link_enclosed_first(href));
        let kept = &self.open_marks[..keep as usize];
        let link_opens = href != Span::EMPTY && !kept.contains(&OpenMark::Link(href));
        let emphasis_opens = self.opener_survives(keep, wanted);
        let word_next = word_next.filter(|_| !link_opens && !emphasis_opens);
        let closers_trailing = self.marks_close(keep, word_next, wanted, href)?;
        let closer_last = if closers_trailing { self.delimiter_last() } else { None };

        self.marks_missing_open(wanted, href, closer_last)?;

        assert!(self.open_count <= OPEN_MARK_COUNT_MAX);

        Ok(())
    }

    fn link_blank(&self, index: usize) -> bool {
        assert!(index < self.open_count as usize);

        if !self.open_marks[index].is_link() {
            return false;
        }

        if self.whitespace_pending_length == 0 {
            return false;
        }

        let written = self.sink.written();
        let content = self.open_offsets[index] as usize + 1;

        assert!(written.get(content - 1) == Some(&b'['));

        whitespace_leading_length(&written[content..]) == written.len() - content
    }

    fn opener_survives(&self, keep: u32, wanted: Marks) -> bool {
        assert!(keep <= self.open_count);
        assert!(!wanted.contains(Marks::CODE));

        let kept = marks_of(&self.open_marks[..keep as usize]);
        let missing = wanted.without(kept);

        if missing.is_empty() {
            return false;
        }

        let closer = self.open_marks[keep as usize..self.open_count as usize]
            .first()
            .filter(|mark| !mark.is_link())
            .map(|mark| mark.delimiter()[0]);

        let delimiters =
            [(Marks::EMPHASIS, b'*'), (Marks::STRIKETHROUGH, b'~'), (Marks::STRONG, b'*')];

        let differing = delimiters
            .iter()
            .any(|&(mark, delimiter)| missing.contains(mark) && closer != Some(delimiter));

        assert!(!missing.contains(Marks::CODE));

        differing || self.underscore_predicted(keep)
    }

    fn link_enclosed_first(&self, href: Span) -> u32 {
        assert!(href.end() <= self.document.text_length());

        let open = &self.open_marks[..self.open_count as usize];

        if href == Span::EMPTY {
            return self.open_count;
        }

        if open.contains(&OpenMark::Link(href)) {
            return self.open_count;
        }

        let (link_count, link_end) = self.mark_run(OpenMark::Link(href));

        if !self.node_starts_with_word(link_end) {
            return self.open_count;
        }

        let enclosed = open
            .iter()
            .position(|&mark| !mark.is_link() && self.mark_persistence(mark) <= link_count);

        assert!(link_count <= self.document.node_count());
        assert!(enclosed.is_none_or(|index| index < open.len()));

        enclosed.map_or(self.open_count, u32_from_usize)
    }

    fn node_starts_with_word(&self, node: u32) -> bool {
        assert!(node == NODE_NONE || node < self.document.node_count());

        if node == NODE_NONE {
            return false;
        }

        let NodeKind::Text { href, marks, text } = self.document.node(node).kind else {
            return false;
        };

        if href != Span::EMPTY {
            return false;
        }

        if marks.contains(Marks::CODE) {
            return false;
        }

        let bytes = self.document.span_bytes(text);

        char_after(bytes, 0)
            .is_some_and(|first| !is_unicode_whitespace(first) && !is_punctuation_char(first))
    }

    fn marks_close(
        &mut self,
        keep: u32,
        word_next: Option<TextBlock>,
        wanted: Marks,
        href: Span,
    ) -> Result<bool> {
        assert!(keep <= self.open_count);
        assert!(word_next.is_none() || self.whitespace_pending_length == 0);
        assert!(!wanted.contains(Marks::CODE));
        assert!(href.end() <= self.document.text_length());

        let closing = keep as usize..self.open_count as usize;
        let emphasis_closed = self.open_marks[closing.clone()].iter().any(|mark| !mark.is_link());
        let link_closed = self.open_marks[closing.clone()].iter().any(|mark| mark.is_link());
        let closers_start = self.sink.length();
        let mut closer_starts = self.closers_write(closing.clone())?;
        let tail = self.punctuation_tail.filter(|&(_, tail_end)| tail_end == closers_start);
        let rotatable = emphasis_closed && !link_closed;

        if let Some(((tail_start, _), block)) = tail.zip(word_next).filter(|_| rotatable) {
            let outer = closer_starts.get(keep as usize).copied();

            self.closed_rotate(closing.clone(), closers_start - tail_start);
            self.sink.tail_rotate(tail_start..closers_start);
            self.guard_close(closing, outer.map(|closer| tail_start + (closer - closers_start)));
            self.gap_escape(tail_start + (self.sink.length() - closers_start), block)?;

            return Ok(false);
        }

        let Some(block) = word_next else {
            self.guard_close(closing, closer_starts.get(keep as usize).copied());

            return Ok(true);
        };

        let mut gaps = Gaps { count: 0, offsets: [0; GAP_COUNT_MAX as usize] };
        let dropped = self.closers_invalid_drop(closing.clone(), &mut closer_starts, &mut gaps);

        assert!(dropped <= closing.len());

        let settled = if dropped > 0 {
            self.closed_last = None;
            self.closers_settle(
                closing.start + dropped..closing.end,
                &mut closer_starts,
                (wanted, href),
                &mut gaps,
            )
        } else {
            self.guard_close(closing.clone(), closer_starts.get(keep as usize).copied());

            0
        };

        self.gaps_resolve(&gaps, block)?;

        Ok(dropped + settled != closing.len())
    }

    fn closers_write(
        &mut self,
        closing: Range<usize>,
    ) -> Result<[u32; OPEN_MARK_COUNT_MAX as usize]> {
        let mut closer_starts = [0u32; OPEN_MARK_COUNT_MAX as usize];

        assert!(closing.end == self.open_count as usize);

        for index in closing.clone().rev() {
            closer_starts[index] = self.sink.length();

            match self.open_marks[index] {
                OpenMark::Link(open_href) => {
                    self.sink.write(b"](")?;
                    url_escape(self.document.span_bytes(open_href), self.sink)?;
                    self.sink.write(b")")?;
                }
                mark @ (OpenMark::Emphasis | OpenMark::Strikethrough | OpenMark::Strong) => {
                    self.sink.write(mark.delimiter())?;
                }
            }
        }

        self.open_count = u32_from_usize(closing.start);

        if !closing.is_empty() {
            self.closed_last = self.closed_batch(closing, &closer_starts);
        }

        assert!(self.open_count <= OPEN_MARK_COUNT_MAX);

        Ok(closer_starts)
    }

    fn gaps_resolve(&mut self, gaps: &Gaps, block: TextBlock) -> Result<()> {
        assert!(gaps.count <= gaps.offsets.len());

        for &gap in gaps.offsets[..gaps.count].iter().rev() {
            self.gap_escape(gap, block)?;
            self.code_junction_merge(gap)?;
        }

        assert!(self.open_count <= OPEN_MARK_COUNT_MAX);

        Ok(())
    }

    fn closers_settle(
        &mut self,
        closed: Range<usize>,
        closer_starts: &mut [u32; OPEN_MARK_COUNT_MAX as usize],
        (wanted, href): (Marks, Span),
        gaps: &mut Gaps,
    ) -> usize {
        assert!(closed.end <= OPEN_MARK_COUNT_MAX as usize);
        assert!(self.open_count as usize <= closed.start);
        assert!(href.end() <= self.document.text_length());

        let mut settled = 0usize;

        for index in closed.clone() {
            let mark = self.open_marks[index];
            let reopen = mark.wanted(wanted, href);

            if self.slot_dropped(index) {
                self.closed_of_open[index] = None;
                settled += 1;

                continue;
            }

            let fused = self.opener_fused(index) && !self.underscore_unfuse(index);

            if !reopen {
                if !fused {
                    break;
                }
            }

            let closer_start = closer_starts[index];

            self.closed_kill(index);
            self.sink.erase(closer_start..self.sink.length());
            settled += 1;

            if !fused {
                self.open_marks[self.open_count as usize] = mark;
                self.open_offsets[self.open_count as usize] = self.open_offsets[index];
                self.open_preceding[self.open_count as usize] = self.open_preceding[index];
                self.open_count += 1;

                continue;
            }

            self.opener_remove(index..closed.end, closer_starts, gaps);

            if reopen {
                break;
            }
        }

        assert!(settled <= closed.len());

        settled
    }

    fn delimiter_last(&self) -> Option<u8> {
        let written = self.sink.written();
        let last = written.len().checked_sub(1)?;
        let escaped = !backslash_run_before(written, last).is_multiple_of(2);

        assert!(last < written.len());

        (!escaped).then(|| written[last])
    }

    fn guard_close(&mut self, closing: Range<usize>, closer: Option<u32>) {
        assert!(closing.start == self.open_count as usize);
        assert!(closing.end <= OPEN_MARK_COUNT_MAX as usize);
        assert!(closer.is_none_or(|offset| offset <= self.sink.length()));

        let Some(guard) = closing.start.checked_sub(1) else {
            return;
        };

        let Some(closer) = closer.filter(|_| !closing.is_empty()) else {
            return;
        };

        if self.open_guards[guard] != Guard::Open {
            return;
        }

        assert!(guard < self.open_count as usize);

        let delimiter = self.open_marks[closing.start].delimiter();

        assert!(self.sink.written()[closer as usize..].starts_with(delimiter));

        self.open_guards[guard] = Guard::Closed { closer, delimiter };
    }

    fn guard_resolve(&mut self, index: usize, gap: u32, gaps: &mut Gaps) -> u32 {
        assert!(index < OPEN_MARK_COUNT_MAX as usize);
        assert!(gap <= self.sink.length());

        let Guard::Closed { closer, delimiter } = self.open_guards[index] else {
            return 0;
        };

        let written = self.sink.written();
        let start = gap as usize;

        assert!(closer > gap);
        assert!(written[closer as usize..].starts_with(delimiter));

        let junction = start > 0
            && written[start - 1] == delimiter[0]
            && written[start..].starts_with(delimiter)
            && backslash_run_before(written, start - 1).is_multiple_of(2);

        if !junction {
            return 0;
        }

        let length = u32_from_usize(delimiter.len());

        self.sink.erase(closer..closer + length);
        gaps.span_removed(closer..closer + length);
        self.sink.erase(gap..gap + length);
        gaps.span_removed(gap..gap + length);

        length
    }

    fn opener_remove(
        &mut self,
        slots: Range<usize>,
        closer_starts: &mut [u32; OPEN_MARK_COUNT_MAX as usize],
        gaps: &mut Gaps,
    ) {
        assert!(slots.start < slots.end);
        assert!(slots.end <= OPEN_MARK_COUNT_MAX as usize);

        let index = slots.start;
        let opener = self.open_offsets[index];
        let length = u32_from_usize(self.open_marks[index].delimiter().len());
        let separator = index.checked_sub(1);

        if let Some(separator) = separator.filter(|&at| self.open_guards[at] == Guard::Open) {
            self.open_guards[separator] = Guard::None;
        }

        self.sink.erase(opener..opener + length);

        let last = self.closed_last;

        if last.is_some_and(|closed| opener < self.closed_history[closed as usize].closer) {
            self.closed_last = None;
        }

        self.punctuation_tail = None;
        gaps.span_removed(opener..opener + length);

        for guard in &mut self.open_guards[slots.clone()] {
            if let Guard::Closed { closer, delimiter } = *guard {
                assert!(closer > opener);

                *guard = Guard::Closed { closer: closer - length, delimiter };
            }
        }

        let guard_closer = match self.open_guards[index] {
            Guard::Closed { closer, .. } => closer + length,
            Guard::None | Guard::Open => opener + length,
        };

        let guard_length = self.guard_resolve(index, opener, gaps);

        let removals =
            [(opener, length), (opener + length, guard_length), (guard_closer, guard_length)];

        for later in &mut closer_starts[index + 1..slots.end] {
            *later = removals_shift(*later, &removals);
        }

        for later in &mut self.open_offsets[index + 1..slots.end] {
            *later = removals_shift(*later, &removals);
        }

        self.closed_shift(|offset| removals_shift(offset, &removals));

        self.open_guards[index] = Guard::None;
        self.preceding_recheck(slots, opener, closer_starts, gaps);
    }

    fn preceding_recheck(
        &mut self,
        slots: Range<usize>,
        opener_removed: u32,
        closer_starts: &mut [u32; OPEN_MARK_COUNT_MAX as usize],
        gaps: &mut Gaps,
    ) {
        assert!(slots.start < slots.end);
        assert!(slots.end <= OPEN_MARK_COUNT_MAX as usize);
        assert!(opener_removed <= self.sink.length());

        let mut pending: Pending = [(0, None); PENDING_MAX as usize];
        let mut pending_count = self.recheck_seed(slots.start, opener_removed, &mut pending);

        for step in 0..PENDING_MAX {
            let Some(last) = pending_count.checked_sub(1) else {
                return;
            };

            let (closed, target) = pending[last];
            pending_count = last;

            let Some(removed_at) = target else {
                if !self.closed_opener_valid(closed) {
                    pending_count = self.recheck_drop(
                        closed,
                        &mut pending,
                        pending_count,
                        slots.clone(),
                        closer_starts,
                        gaps,
                    );
                }

                continue;
            };

            let recheck = self.closed_recheck(closed, removed_at);

            let Some(recheck) = self.recheck_resolve(
                closed,
                recheck,
                &mut pending[..pending_count],
                slots.clone(),
                closer_starts,
                gaps,
            ) else {
                continue;
            };

            if recheck == Recheck::Kept {
                if step == 0 {
                    self.preceding_inherit(closed, slots.clone(), removed_at);
                }
            }

            if recheck == Recheck::Dropped {
                pending_count = self.recheck_drop(
                    closed,
                    &mut pending,
                    pending_count,
                    slots.clone(),
                    closer_starts,
                    gaps,
                );
            }
        }

        assert!(pending_count == 0);
    }

    fn recheck_seed(&mut self, index: usize, opener_removed: u32, pending: &mut Pending) -> usize {
        assert!(index < OPEN_MARK_COUNT_MAX as usize);
        assert!(opener_removed <= self.sink.length());

        let mut count = 0usize;
        let first = self.open_preceding[index].take();

        if let Some(following) = self.closed_opening_at(opener_removed) {
            pending[count] = (following, None);
            count += 1;
        }

        if let Some(first) = first {
            pending[count] = (first, Some(opener_removed));
            count += 1;
        }

        assert!(count <= 2);
        assert!(self.open_preceding[index].is_none());

        count
    }

    fn recheck_resolve(
        &mut self,
        closed: u8,
        recheck: Recheck,
        pending: &mut [(u8, Option<u32>)],
        slots: Range<usize>,
        closer_starts: &mut [u32; OPEN_MARK_COUNT_MAX as usize],
        gaps: &mut Gaps,
    ) -> Option<Recheck> {
        assert!(slots.end <= OPEN_MARK_COUNT_MAX as usize);

        if recheck != Recheck::Fused {
            return Some(recheck);
        }

        let entry = self.closed_history[usize::from(closed)];

        assert!(entry.live);

        if self.closed_merge(closed, slots.end, closer_starts, gaps) {
            let length = entry.delimiter_length();

            for at in pending.iter_mut().filter_map(|item| item.1.as_mut()) {
                *at -= if *at > entry.closer { length * 2 } else { 0 };
            }

            return None;
        }

        let underscored = self.closed_underscore(closed);

        assert!(!underscored || entry.mark.underscorable());

        Some(if underscored { Recheck::Kept } else { Recheck::Dropped })
    }

    fn recheck_drop(
        &mut self,
        closed: u8,
        pending: &mut Pending,
        pending_count: usize,
        slots: Range<usize>,
        closer_starts: &mut [u32; OPEN_MARK_COUNT_MAX as usize],
        gaps: &mut Gaps,
    ) -> usize {
        assert!(pending_count <= pending.len());
        assert!(slots.end <= OPEN_MARK_COUNT_MAX as usize);

        let entry = self.closed_history[usize::from(closed)];
        let length = entry.delimiter_length();
        let mut count = pending_count;

        self.pair_drop(closed, slots.end, closer_starts, gaps);

        for at in pending[..count].iter_mut().filter_map(|item| item.1.as_mut()) {
            *at = offset_after_pair_removal(*at, entry);
        }

        let exposed = [
            self.closed_opening_at(entry.opener).map(|following| (following, None)),
            self.closed_opening_at(entry.closer - length).map(|following| (following, None)),
            entry.preceding.map(|preceding| (preceding, Some(entry.opener))),
            entry.inner.map(|inner| (inner, Some(entry.closer - length))),
        ];

        for item in exposed.into_iter().flatten() {
            assert!(count < pending.len());

            pending[count] = item;
            count += 1;
        }

        assert!(count <= pending_count + exposed.len());

        count
    }

    fn closed_opening_at(&self, position: u32) -> Option<u8> {
        assert!(position <= self.sink.length());

        let count = self.closed_count;

        assert!(u32::from(count) <= CLOSED_HISTORY_MAX);

        (0..count).find(|&index| {
            let entry = self.closed_history[usize::from(index)];

            entry.live && entry.opener == position
        })
    }

    fn closed_opener_valid(&self, index: u8) -> bool {
        let entry = self.closed_history[usize::from(index)];
        let written = self.sink.written();
        let star = entry.mark.delimiter();
        let opener = entry.opener as usize;
        let underscored = entry.mark.underscorable() && written[opener..].starts_with(b"_");

        let intact = entry.live
            && (underscored || written[opener..].starts_with(star))
            && written[entry.closer as usize..].starts_with(&written[opener..opener + star.len()]);

        if !intact {
            return true;
        }

        let previous = char_before(written, opener);
        let next = char_after(written, opener + star.len());

        let open_previous = previous.is_none_or(|character| {
            is_unicode_whitespace(character) || is_punctuation_char(character)
        });

        let flanking = next.is_some_and(|character| !is_unicode_whitespace(character))
            && (next.is_some_and(|character| !is_punctuation_char(character)) || open_previous);

        flanking && (!underscored || open_previous)
    }

    fn preceding_inherit(&mut self, closed: u8, slots: Range<usize>, opener: u32) {
        assert!(slots.start < slots.end);
        assert!(slots.end <= OPEN_MARK_COUNT_MAX as usize);
        assert!(opener <= self.sink.length());

        let inheritor = (slots.start + 1..slots.end)
            .find(|&later| self.open_offsets[later] == opener && !self.open_marks[later].is_link());

        if let Some(later) = inheritor {
            self.open_preceding[later].get_or_insert(closed);

            return;
        }

        let following = self.closed_opening_at(opener).filter(|&following| following != closed);

        if let Some(following) = following {
            self.closed_history[usize::from(following)].preceding.get_or_insert(closed);
        }
    }

    fn closed_recheck(&mut self, index: u8, removed_at: u32) -> Recheck {
        assert!(removed_at <= self.sink.length());

        let closed = self.closed_history[index as usize];

        if !closed.live {
            return Recheck::Absent;
        }

        let star = closed.mark.delimiter();
        let length = u32_from_usize(star.len());
        let underscore: &[u8] = if length == 1 { b"_" } else { b"__" };
        let written = self.sink.written();
        let underscored = closed.mark.underscorable() && self.closed_form_is(closed, underscore);

        if closed.closer + length != removed_at {
            return Recheck::Absent;
        }

        let formed = underscored || self.closed_form_is(closed, star);

        if !formed {
            return Recheck::Absent;
        }

        let before = char_before(written, closed.closer as usize);
        let after = char_after(written, removed_at as usize);

        let after_open = after.is_none_or(|character| {
            is_unicode_whitespace(character) || is_punctuation_char(character)
        });

        let star_valid = before.is_some_and(|character| !is_unicode_whitespace(character))
            && (before.is_some_and(|character| !is_punctuation_char(character)) || after_open);

        let fused = after == Some(char::from(star[0]));

        if !star_valid {
            return Recheck::Dropped;
        }

        if underscored {
            if !fused {
                self.sink.overwrite(closed.opener, star);
                self.sink.overwrite(closed.closer, star);

                return Recheck::Kept;
            }

            assert!(after_open);

            return Recheck::Kept;
        }

        if !fused {
            return Recheck::Kept;
        }

        Recheck::Fused
    }

    fn closed_form_is(&self, closed: ClosedMark, form: &[u8]) -> bool {
        assert!(closed.opener < closed.closer);
        assert!(closed.closer <= self.sink.length());

        let written = self.sink.written();

        written[closed.opener as usize..].starts_with(form)
            && written[closed.closer as usize..].starts_with(form)
    }

    fn closed_underscore(&mut self, index: u8) -> bool {
        let closed = self.closed_history[usize::from(index)];
        let underscore: &[u8] = if closed.delimiter_length() == 1 { b"_" } else { b"__" };

        let guarded =
            self.open_guards[..self.open_count as usize].iter().any(|guard| *guard != Guard::None);

        assert!(closed.live);

        if !closed.mark.underscorable() {
            return false;
        }

        if guarded {
            return false;
        }

        if !self.underscore_valid(closed) {
            return false;
        }

        self.sink.overwrite(closed.opener, underscore);
        self.sink.overwrite(closed.closer, underscore);

        assert!(self.sink.written()[closed.closer as usize..].starts_with(underscore));

        true
    }

    fn closed_merge(
        &mut self,
        index: u8,
        end: usize,
        closer_starts: &mut [u32; OPEN_MARK_COUNT_MAX as usize],
        gaps: &mut Gaps,
    ) -> bool {
        assert!(end <= OPEN_MARK_COUNT_MAX as usize);

        let closed = self.closed_history[usize::from(index)];
        let length = closed.delimiter_length();
        let next = closed.closer + length;

        let open = (0..end)
            .find(|&slot| self.open_offsets[slot] == next && self.open_marks[slot] == closed.mark);

        let later = (0..self.closed_count).find(|&other| {
            let entry = self.closed_history[usize::from(other)];

            other != index && entry.live && entry.opener == next && entry.mark == closed.mark
        });

        if open.is_none() {
            if later.is_none() {
                return false;
            }
        }

        assert!(closed.live);
        assert!(self.sink.written()[next as usize..].starts_with(closed.mark.delimiter()));

        self.sink.erase(closed.closer..closed.closer + length * 2);
        self.closed_history[usize::from(index)].live = false;
        gaps.span_removed(closed.closer..closed.closer + length * 2);

        if let Some(other) = later {
            let entry = &mut self.closed_history[usize::from(other)];
            entry.opener = closed.opener;
            entry.preceding = closed.preceding;
        }

        self.closed_shift(|offset| offset_after_merge(offset, closed));
        self.closed_last = self.closed_last.filter(|&other| other != index);

        for offset in closer_starts[..end].iter_mut().chain(&mut self.open_offsets[..end]) {
            *offset = offset_after_merge(*offset, closed);
        }

        for slot in &mut self.open_preceding[..end] {
            *slot = slot.filter(|&other| other != index);
        }

        for guard in &mut self.open_guards[..end] {
            if let Guard::Closed { closer, .. } = guard {
                *closer = offset_after_merge(*closer, closed);
            }
        }

        if let Some(slot) = open {
            self.open_offsets[slot] = closed.opener;
            self.open_preceding[slot] = closed.preceding;
        }

        true
    }

    fn pair_drop(
        &mut self,
        index: u8,
        end: usize,
        closer_starts: &mut [u32; OPEN_MARK_COUNT_MAX as usize],
        gaps: &mut Gaps,
    ) {
        assert!(end <= OPEN_MARK_COUNT_MAX as usize);

        let closed = self.closed_history[index as usize];
        let length = closed.delimiter_length();

        assert!(closed.live);
        assert!(closed.opener + length <= closed.closer);

        self.sink.erase(closed.closer..closed.closer + length);
        self.sink.erase(closed.opener..closed.opener + length);
        gaps.pair_removed(closed);
        self.closed_history[index as usize].live = false;

        for offset in &mut closer_starts[..end] {
            *offset = offset_after_pair_removal(*offset, closed);
        }

        for offset in &mut self.open_offsets[..end] {
            *offset = offset_after_pair_removal(*offset, closed);
        }

        self.closed_shift(|offset| offset_after_pair_removal(offset, closed));
        self.closed_last = self.closed_last.filter(|&other| other != index);

        for preceding in &mut self.open_preceding[..end] {
            *preceding = preceding.filter(|&other| other != index);
        }

        for guard in &mut self.open_guards[..end] {
            if let Guard::Closed { closer, .. } = guard {
                *closer = offset_after_pair_removal(*closer, closed);
            }
        }

        assert!(self.sink.length() >= closed.opener);
    }

    fn closed_batch(
        &mut self,
        closing: Range<usize>,
        closer_starts: &[u32; OPEN_MARK_COUNT_MAX as usize],
    ) -> Option<u8> {
        assert!(closing.end <= OPEN_MARK_COUNT_MAX as usize);

        self.closed_of_open[closing.clone()].fill(None);

        if usize::from(self.closed_count) + closing.len() > CLOSED_HISTORY_MAX as usize {
            self.closed_compact(closing.end);
        }

        if usize::from(self.closed_count) + closing.len() > CLOSED_HISTORY_MAX as usize {
            return None;
        }

        let mut inner: Option<u8> = None;

        for index in closing.rev() {
            let mark = self.open_marks[index];

            if mark.is_link() {
                inner = None;

                continue;
            }

            let closer = closer_starts[index];

            let adjacent = inner.filter(|&previous| {
                let entry = self.closed_history[usize::from(previous)];

                entry.closer + entry.delimiter_length() == closer
            });

            assert!(self.open_offsets[index] < closer);
            assert!(self.sink.written()[closer as usize..].starts_with(mark.delimiter()));

            let pushed = self.closed_count;

            self.closed_history[usize::from(pushed)] = ClosedMark {
                closer,
                inner: adjacent,
                live: true,
                mark,
                opener: self.open_offsets[index],
                preceding: self.open_preceding[index],
            };

            self.closed_count += 1;
            self.closed_of_open[index] = Some(pushed);
            inner = Some(pushed);
        }

        inner
    }

    fn slot_dropped(&self, index: usize) -> bool {
        assert!(index < OPEN_MARK_COUNT_MAX as usize);
        assert!(u32::from(self.closed_count) <= CLOSED_HISTORY_MAX);

        self.closed_of_open[index]
            .is_some_and(|closed| !self.closed_history[usize::from(closed)].live)
    }

    fn closed_kill(&mut self, index: usize) {
        assert!(index < OPEN_MARK_COUNT_MAX as usize);

        let Some(closed) = self.closed_of_open[index].take() else {
            return;
        };

        assert!(closed < self.closed_count);

        self.closed_history[usize::from(closed)].live = false;
        self.closed_last = self.closed_last.filter(|&last| last != closed);
    }

    fn closed_rotate(&mut self, closing: Range<usize>, delta: u32) {
        assert!(closing.end <= OPEN_MARK_COUNT_MAX as usize);
        assert!(delta > 0);

        for slot in self.closed_of_open[closing].iter().flatten() {
            let entry = &mut self.closed_history[usize::from(*slot)];

            assert!(entry.closer >= delta);

            entry.closer -= delta;

            assert!(entry.opener < entry.closer);
        }
    }

    fn closed_shift(&mut self, shift: impl Fn(u32) -> u32) {
        let count = usize::from(self.closed_count);

        assert!(count <= CLOSED_HISTORY_MAX as usize);

        for entry in self.closed_history[..count].iter_mut().filter(|entry| entry.live) {
            entry.opener = shift(entry.opener);
            entry.closer = shift(entry.closer);

            assert!(entry.opener < entry.closer);
        }
    }

    fn closed_compact(&mut self, closing_end: usize) {
        let mut reachable = [false; CLOSED_HISTORY_MAX as usize];
        let mut stack = [0u8; CLOSED_HISTORY_MAX as usize];
        let mut stack_count = 0usize;

        assert!(closing_end <= OPEN_MARK_COUNT_MAX as usize);
        assert!(closing_end >= self.open_count as usize);

        let roots = self.open_preceding[..closing_end].iter().copied().chain([self.closed_last]);

        for root in roots.flatten() {
            if !reachable[usize::from(root)] {
                reachable[usize::from(root)] = true;
                stack[stack_count] = root;
                stack_count += 1;
            }
        }

        for _ in 0..CLOSED_HISTORY_MAX {
            let Some(top) = stack_count.checked_sub(1) else {
                break;
            };

            let entry = self.closed_history[usize::from(stack[top])];
            stack_count = top;

            for linked in [entry.preceding, entry.inner].into_iter().flatten() {
                if !reachable[usize::from(linked)] {
                    reachable[usize::from(linked)] = true;
                    stack[stack_count] = linked;
                    stack_count += 1;
                }
            }
        }

        assert!(stack_count == 0);

        self.closed_relocate(&reachable);
    }

    fn closed_relocate(&mut self, reachable: &[bool; CLOSED_HISTORY_MAX as usize]) {
        let mut remap = [None; CLOSED_HISTORY_MAX as usize];
        let mut kept = 0u8;

        for index in 0..usize::from(self.closed_count) {
            if reachable[index] {
                if self.closed_history[index].live {
                    self.closed_history[usize::from(kept)] = self.closed_history[index];
                    remap[index] = Some(kept);
                    kept += 1;
                }
            }
        }

        for entry in &mut self.closed_history[..usize::from(kept)] {
            entry.preceding = entry.preceding.and_then(|slot| remap[usize::from(slot)]);
            entry.inner = entry.inner.and_then(|slot| remap[usize::from(slot)]);
        }

        for slot in &mut self.open_preceding {
            *slot = slot.and_then(|closed| remap[usize::from(closed)]);
        }

        self.closed_of_open = [None; OPEN_MARK_COUNT_MAX as usize];
        self.closed_last = self.closed_last.and_then(|last| remap[usize::from(last)]);
        self.closed_count = kept;

        assert!(u32::from(kept) <= CLOSED_HISTORY_MAX);
    }

    fn underscore_rescue(
        &mut self,
        missing: &[Option<OpenMark>; 4],
        closers_end: u32,
        closer_last: Option<u8>,
    ) -> Option<u8> {
        assert!(closers_end <= self.sink.length());

        let Some(last) = self.closed_last.filter(|&last| {
            let closed = self.closed_history[usize::from(last)];

            closed.live && closed.mark.underscorable() && self.sink.length() == closers_end
        }) else {
            return closer_last;
        };

        let closed = self.closed_history[usize::from(last)];
        let length = u32_from_usize(closed.mark.delimiter().len());
        let open = &self.open_marks[..self.open_count as usize];
        let ordered = self.openers_unfused(missing, closers_end, closer_last);
        let first = ordered.iter().flatten().find(|mark| !open.contains(mark));
        let fused = first.is_some_and(|mark| closer_last == Some(mark.delimiter()[0]));
        let guarded = self.open_guards[..open.len()].iter().any(|guard| *guard != Guard::None);

        if !fused {
            return closer_last;
        }

        if guarded {
            return closer_last;
        }

        if closed.closer + length != closers_end {
            return closer_last;
        }

        if !self.underscore_valid(closed) {
            return closer_last;
        }

        let underscore: &[u8] = if length == 1 { b"_" } else { b"__" };

        self.sink.overwrite(closed.opener, underscore);
        self.sink.overwrite(closed.closer, underscore);

        Some(b'_')
    }

    fn underscore_unfuse(&mut self, index: usize) -> bool {
        assert!(index < OPEN_MARK_COUNT_MAX as usize);

        let Some(preceding) = self.open_preceding[index].filter(|&preceding| {
            let closed = self.closed_history[usize::from(preceding)];

            closed.live && closed.mark.underscorable()
        }) else {
            return false;
        };

        let closed = self.closed_history[usize::from(preceding)];
        let delimiter = closed.mark.delimiter();
        let length = u32_from_usize(delimiter.len());
        let open = self.open_count as usize;
        let guarded = self.open_guards[..open].iter().any(|guard| *guard != Guard::None);
        let adjacent = closed.closer + length == self.open_offsets[index];
        let intact = self.closed_form_is(closed, delimiter);

        if guarded {
            return false;
        }

        if !adjacent {
            return false;
        }

        if !intact {
            return false;
        }

        if !self.underscore_valid(closed) {
            return false;
        }

        let underscore: &[u8] = if length == 1 { b"_" } else { b"__" };

        assert!(closed.opener < closed.closer);
        assert!(self.open_offsets[index] <= self.sink.length());

        self.sink.overwrite(closed.opener, underscore);
        self.sink.overwrite(closed.closer, underscore);

        true
    }

    fn underscore_valid(&self, closed: ClosedMark) -> bool {
        assert!(closed.opener < closed.closer);

        let written = self.sink.written();
        let before_closer = char_before(written, closed.closer as usize);

        underscore_fits(written, closed, before_closer, closed.closer as usize)
    }

    fn underscore_predicted(&self, keep: u32) -> bool {
        assert!(keep <= self.open_count);

        let keep = keep as usize;
        let open_count = self.open_count as usize;

        if keep >= open_count {
            return false;
        }

        if self.open_guards[..keep].iter().any(|guard| *guard != Guard::None) {
            return false;
        }

        let mark = self.open_marks[keep];

        if !matches!(mark, OpenMark::Emphasis | OpenMark::Strong) {
            return false;
        }

        let written = self.sink.written();

        let before_closer = match self.open_marks.get(keep + 1).filter(|_| keep + 1 < open_count) {
            Some(OpenMark::Link(_)) => Some(')'),
            Some(inner) => inner.delimiter().last().map(|&byte| char::from(byte)),
            None => char_before(written, written.len()),
        };

        let closed = ClosedMark {
            closer: u32_from_usize(written.len()),
            inner: None,
            live: true,
            mark,
            opener: self.open_offsets[keep],
            preceding: None,
        };

        assert!(closed.opener < closed.closer);

        underscore_fits(written, closed, before_closer, written.len())
    }

    fn opener_fused(&self, index: usize) -> bool {
        assert!(index < OPEN_MARK_COUNT_MAX as usize);

        let mark = self.open_marks[index];
        let offset = self.open_offsets[index] as usize;
        let written = self.sink.written();

        assert!(offset <= written.len());

        if mark.is_link() {
            return false;
        }

        if offset == 0 {
            return false;
        }

        if written[offset - 1] != mark.delimiter()[0] {
            return false;
        }

        backslash_run_before(written, offset - 1).is_multiple_of(2)
    }

    fn closers_invalid_drop(
        &mut self,
        closing: Range<usize>,
        closer_starts: &mut [u32; OPEN_MARK_COUNT_MAX as usize],
        gaps: &mut Gaps,
    ) -> usize {
        assert!(closing.end <= OPEN_MARK_COUNT_MAX as usize);

        let mut dropped = 0usize;

        for index in closing.clone() {
            let mark = self.open_marks[index];

            if self.slot_dropped(index) {
                self.closed_of_open[index] = None;
                dropped += 1;

                continue;
            }

            if mark.is_link() {
                break;
            }

            let delimiter = mark.delimiter()[0];

            let run_last = (index..closing.end)
                .take_while(|&inner| {
                    self.open_marks[inner].delimiter()[0] == delimiter && !self.slot_dropped(inner)
                })
                .last()
                .unwrap_or(index);

            let closer_start = closer_starts[index];
            let previous = char_before(self.sink.written(), closer_starts[run_last] as usize);

            if !previous.is_some_and(is_punctuation_char) {
                break;
            }

            self.closed_kill(index);
            self.sink.erase(closer_start..self.sink.length());
            self.opener_remove(index..closing.end, closer_starts, gaps);
            dropped += 1;
        }

        assert!(dropped <= closing.len());

        dropped
    }

    fn gap_escape(&mut self, offset: u32, block: TextBlock) -> Result<()> {
        assert!(offset <= self.sink.length());

        let mut position = offset;

        for _ in 0..GAP_SCAN_BYTES {
            let Some(&byte) = self.sink.written().get(position as usize) else {
                break;
            };

            if matches!(byte, b'[' | b']') {
                break;
            }

            let gap_byte = position == offset;
            let considered = gap_byte || matches!(byte, b':' | b'.' | b')' | b'\\');
            let step = if considered { self.gap_escape_at(position, gap_byte, block)? } else { 1 };
            position += step;
        }

        assert!(position >= offset);

        Ok(())
    }

    fn delimiter_at(&self, position: u32) -> bool {
        assert!(position <= self.sink.length());
        assert!(u32::from(self.closed_count) <= CLOSED_HISTORY_MAX);

        let open = &self.open_marks[..self.open_count as usize];

        let open_covers = open.iter().zip(&self.open_offsets).any(|(mark, &offset)| {
            let length = u32_from_usize(mark.delimiter().len());

            !mark.is_link() && (offset..offset + length).contains(&position)
        });

        let closed_covers =
            self.closed_history[..usize::from(self.closed_count)].iter().any(|entry| {
                let length = entry.delimiter_length();

                entry.live
                    && ((entry.opener..entry.opener + length).contains(&position)
                        || (entry.closer..entry.closer + length).contains(&position))
            });

        open_covers || closed_covers
    }

    fn gap_escape_at(&mut self, offset: u32, gap_byte: bool, block: TextBlock) -> Result<u32> {
        assert!(offset < self.sink.length());

        let written = self.sink.written();
        let start = offset as usize;
        let backslash = written.get(start) == Some(&b'\\');
        let at = start + usize::from(backslash);
        let target = written.get(at).copied();
        let previous = start.checked_sub(1).map(|index| written[index]);
        let next = written.get(at + 1).copied().or(self.core_first);
        let in_link = self.open_marks[..self.open_count as usize].iter().any(|mark| mark.is_link());
        let underscore_reconsidered = gap_byte && !self.delimiter_at(u32_from_usize(at));

        let wanted = match (target, backslash) {
            (Some(b'_'), _) if underscore_reconsidered => {
                !previous.is_some_and(|byte| byte.is_ascii_alphanumeric())
            }
            (Some(b'@'), _) if gap_byte => {
                !in_link
                    && previous.is_some_and(email_local_ok)
                    && next.is_some_and(email_domain_ok)
            }
            (Some(b'#'), false) if gap_byte => {
                block == TextBlock::Heading
                    && previous.is_none_or(|byte| matches!(byte, b' ' | b'\t'))
            }
            (Some(b':'), _) if next != Some(b'-') => {
                !in_link && autolink_scheme_before(&written[..start]) && next == Some(b'/')
            }
            (Some(b'.'), _) => {
                list_number_before(&written[..start], self.line_first)
                    || (!in_link && written[..start].ends_with(b"www"))
            }
            (Some(b')'), _) => list_number_before(&written[..start], self.line_first),
            _ => backslash,
        };

        if wanted != backslash {
            if backslash {
                self.sink.erase(offset..offset + 1);
                self.closed_shift(|other| if other > offset { other - 1 } else { other });
            } else {
                self.sink.write_byte(b'\\')?;
                self.sink.tail_rotate(offset..self.sink.length() - 1);
                self.closed_shift(|other| if other >= offset { other + 1 } else { other });
            }
        }

        assert!((self.sink.written()[start] == b'\\') == wanted);

        Ok(1 + u32::from(wanted))
    }

    fn lookahead(&self, after: &[u8]) -> Lookahead {
        let document = self.document;
        let mut lookahead = Lookahead::EMPTY;
        let mut node = document.node(self.inline_current).sibling_next;

        lookahead.fill_from(after);

        for _ in 0..document.node_count() {
            if lookahead.full() {
                break;
            }

            if node == NODE_NONE {
                break;
            }

            let NodeKind::Text { text, .. } = document.node(node).kind else {
                break;
            };

            lookahead.fill_from(document.span_bytes(text));
            node = document.node(node).sibling_next;
        }

        assert!(u32::from(lookahead.length) < ENTITY_WINDOW_BYTES);

        lookahead
    }

    fn sibling_first_byte(&self) -> Option<u8> {
        let document = self.document;
        let next = document.node(self.inline_current).sibling_next;

        if next == NODE_NONE {
            return None;
        }

        assert!(next < document.node_count());

        match document.node(next).kind {
            NodeKind::Text { text, .. } | NodeKind::HTMLInline { text } => {
                document.span_bytes(text).first().copied()
            }
            NodeKind::HardBreak => Some(b'\n'),
            NodeKind::Image { href, .. } => Some(if href == Span::EMPTY { b'!' } else { b'[' }),
            NodeKind::BlockQuote
            | NodeKind::CodeBlock { .. }
            | NodeKind::Document
            | NodeKind::Heading { .. }
            | NodeKind::HTMLBlock { .. }
            | NodeKind::List { .. }
            | NodeKind::ListItem { .. }
            | NodeKind::Paragraph
            | NodeKind::Table { .. }
            | NodeKind::TableCell { .. }
            | NodeKind::TableRow { .. }
            | NodeKind::ThematicBreak
            | NodeKind::Unused => None,
        }
    }

    fn openers_unfused(
        &self,
        missing: &[Option<OpenMark>; 4],
        closers_end: u32,
        closer_last: Option<u8>,
    ) -> [Option<OpenMark>; 4] {
        assert!(closers_end <= self.sink.length());

        let open = &self.open_marks[..self.open_count as usize];
        let mut ordered = *missing;

        if self.sink.length() != closers_end {
            return ordered;
        }

        let Some(first) =
            ordered.iter().position(|slot| slot.is_some_and(|mark| !open.contains(&mark)))
        else {
            return ordered;
        };

        let fused = ordered[first].is_some_and(|mark| closer_last == Some(mark.delimiter()[0]));

        let differing = ordered[first + 1..].iter().position(|slot| {
            slot.is_some_and(|mark| {
                !open.contains(&mark) && closer_last != Some(mark.delimiter()[0])
            })
        });

        if let (true, Some(offset)) = (fused, differing) {
            let rotated: &mut [Option<OpenMark>] = &mut ordered[first..=first + 1 + offset];

            rotated.rotate_right(1);
        }

        assert!(ordered.iter().flatten().count() == missing.iter().flatten().count());

        ordered
    }

    fn openers_plan(
        &self,
        missing: &[Option<OpenMark>; 4],
        closers_end: u32,
        closer_last: Option<u8>,
    ) -> ([Option<OpenMark>; 4], u32) {
        assert!(closers_end <= self.sink.length());

        let open = &self.open_marks[..self.open_count as usize];
        let word_before = self.word_before_is();

        let link_opening =
            missing.iter().flatten().any(|mark| mark.is_link() && !open.contains(mark));

        let link_blocks_openers = link_opening && word_before;
        let ordered = self.openers_unfused(missing, closers_end, closer_last);
        let fusing = (self.sink.length() == closers_end).then_some(closer_last).flatten();
        let (mut plan, plan_count) = openers_sequence(&ordered, open, fusing, link_blocks_openers);

        if word_before {
            let adjacent = plan[..plan_count as usize]
                .iter()
                .flatten()
                .position(|mark| mark.is_link())
                .unwrap_or(plan_count as usize);

            if adjacent > 0 {
                let innermost = plan[adjacent - 1].map(|mark| mark.delimiter()[0]);

                for slot in &mut plan[..adjacent] {
                    if slot.map(|mark| mark.delimiter()[0]) != innermost {
                        *slot = None;
                    }
                }
            }
        }

        assert!(plan_count as usize <= missing.len());

        (plan, plan_count)
    }

    fn marks_missing_open(
        &mut self,
        wanted: Marks,
        href: Span,
        closer_last: Option<u8>,
    ) -> Result<()> {
        assert!(!wanted.contains(Marks::CODE));
        assert!(href.end() <= self.document.text_length());

        let closers_end = self.sink.length();

        let candidates: [Option<OpenMark>; 4] = [
            if href == Span::EMPTY { None } else { Some(OpenMark::Link(href)) },
            wanted.contains(Marks::STRONG).then_some(OpenMark::Strong),
            wanted.contains(Marks::EMPHASIS).then_some(OpenMark::Emphasis),
            wanted.contains(Marks::STRIKETHROUGH).then_some(OpenMark::Strikethrough),
        ];

        let persistence = self.candidates_persistence(&candidates);
        let mut order = [0usize, 1, 2, 3];

        order.sort_unstable_by_key(|&position| (Reverse(persistence[position]), position));

        let missing = order.map(|position| candidates[position]);

        let any_missing = missing
            .iter()
            .flatten()
            .any(|mark| !self.open_marks[..self.open_count as usize].contains(mark));

        if any_missing {
            self.whitespace_flush()?;
        }

        let closer_last = self.underscore_rescue(&missing, closers_end, closer_last);
        let (plan, plan_count) = self.openers_plan(&missing, closers_end, closer_last);
        let opened_first = self.open_count as usize;

        for mark in plan.into_iter().take(plan_count as usize).flatten() {
            if mark.is_link() {
                self.image_opener_break()?;
            }

            let opener = self.sink.length();
            self.open_guards[self.open_count as usize] = Guard::None;
            self.open_offsets[self.open_count as usize] = opener;

            let preceding = self.closed_last.filter(|&last| {
                let closed = self.closed_history[usize::from(last)];

                closed.live && closed.closer + closed.delimiter_length() == opener
            });

            self.open_preceding[self.open_count as usize] = preceding;
            self.sink.write(mark.delimiter())?;
            self.open_marks[self.open_count as usize] = mark;
            self.open_count += 1;
        }

        self.guard_open(opened_first, closers_end, closer_last);

        Ok(())
    }

    fn guard_open(&mut self, first: usize, closers_end: u32, closer_last: Option<u8>) {
        assert!(closers_end <= self.sink.length());

        let open_count = self.open_count as usize;

        assert!(first <= open_count);

        if first + 2 > open_count {
            return;
        }

        let separator = self.open_marks[first];
        let fused = self.open_marks[first + 1];
        let fused_char = fused.delimiter()[0];

        let guarded = !separator.is_link()
            && self.open_offsets[first] == closers_end
            && closer_last == Some(fused_char)
            && separator.delimiter()[0] != fused_char
            && self.open_offsets[first + 1]
                == closers_end + u32_from_usize(separator.delimiter().len());

        if guarded {
            self.open_guards[first] = Guard::Open;
        }
    }

    fn image_opener_break(&mut self) -> Result<()> {
        let written = self.sink.written();

        if written.last() != Some(&b'!') {
            return Ok(());
        }

        let backslash_count =
            written.iter().rev().skip(1).take_while(|&&byte| byte == b'\\').count();

        if backslash_count % 2 == 1 {
            return Ok(());
        }

        let bang = self.sink.byte_last_take();

        assert!(bang == Some(b'!'));

        self.sink.write(b"\\!")
    }

    fn mark_persistence(&self, mark: OpenMark) -> u32 {
        assert!(mark != OpenMark::Link(Span::EMPTY));

        self.mark_run(mark).0
    }

    fn mark_run(&self, mark: OpenMark) -> (u32, u32) {
        assert!(mark != OpenMark::Link(Span::EMPTY));

        let document = self.document;
        let mut node = self.inline_current;
        let mut count = 0u32;
        let mut adjacent = true;
        let mut href_previous = Span::EMPTY;
        let mut blank_previous = false;

        for _ in 0..document.node_count() {
            if node == NODE_NONE {
                break;
            }

            match document.node(node).kind {
                NodeKind::Text { href, text, .. } => {
                    let bytes = document.span_bytes(text);
                    let blank = whitespace_leading_length(bytes) == bytes.len();
                    let collapsed = blank && blank_previous && href == href_previous;
                    let step = self.mark_run_text(node, mark, href_previous);
                    href_previous = href;

                    if step.is_none() {
                        break;
                    }

                    count += u32::from(!blank);
                    blank_previous = blank;

                    if !collapsed {
                        adjacent = (blank && step == Some(false))
                            || whitespace_trailing_length(bytes) == 0
                            || mark == OpenMark::Link(href);
                    }
                }
                NodeKind::HTMLInline { .. } => {}
                NodeKind::HardBreak if self.break_is_space(node) => adjacent = false,
                NodeKind::BlockQuote
                | NodeKind::CodeBlock { .. }
                | NodeKind::Document
                | NodeKind::HardBreak
                | NodeKind::HTMLBlock { .. }
                | NodeKind::Heading { .. }
                | NodeKind::Image { .. }
                | NodeKind::List { .. }
                | NodeKind::ListItem { .. }
                | NodeKind::Paragraph
                | NodeKind::Table { .. }
                | NodeKind::TableCell { .. }
                | NodeKind::TableRow { .. }
                | NodeKind::ThematicBreak
                | NodeKind::Unused => break,
            }

            let successor = self.inline_successor(node);

            if successor != NODE_NONE {
                if document.node(successor).parent != document.node(node).parent {
                    adjacent = false;
                }
            }

            node = successor;
        }

        assert!(node == NODE_NONE || node < document.node_count());

        (count, if adjacent { node } else { NODE_NONE })
    }

    fn mark_run_text(&self, node: u32, mark: OpenMark, href_previous: Span) -> Option<bool> {
        assert!(node < self.document.node_count());
        assert!(mark != OpenMark::Link(Span::EMPTY));
        assert!(href_previous.end() <= self.document.text_length());

        let document = self.document;

        let NodeKind::Text { href, marks, text } = document.node(node).kind else {
            return None;
        };

        let bytes = document.span_bytes(text);
        let blank = whitespace_leading_length(bytes) == bytes.len();
        let leading = blank && self.link_leads(node, href);
        let transparent = blank && (href == Span::EMPTY || href == href_previous || leading);

        let entered = node != self.inline_current
            && href != Span::EMPTY
            && href != href_previous
            && !self.link_covered(node, mark, href);

        assert!(!transparent || blank);

        if entered {
            return None;
        }

        if !transparent {
            let marks = self.marks_buried_strip(node, marks, href);

            let continues =
                mark.wanted(marks.without(Marks::CODE), href) && !self.tail_unclosable(node, mark);

            if !continues {
                return None;
            }
        }

        Some(transparent)
    }

    fn link_covered(&self, first: u32, mark: OpenMark, href: Span) -> bool {
        assert!(first < self.document.node_count());
        assert!(mark != OpenMark::Link(Span::EMPTY));
        assert!(href != Span::EMPTY);

        if mark.is_link() {
            return true;
        }

        let document = self.document;
        let (marks_first, href_first) = self.text_marks(first);
        let marks_first = self.marks_buried_strip(first, marks_first, href_first);
        let mut node = first;
        let mut split = false;

        for _ in 0..document.node_count() {
            if node == NODE_NONE {
                return true;
            }

            assert!(first <= node);

            let NodeKind::Text { href: node_href, marks, text } = document.node(node).kind else {
                return true;
            };

            let bytes = document.span_bytes(text);
            let blank = whitespace_leading_length(bytes) == bytes.len();

            if node_href != href {
                return true;
            }

            split = split || (!blank && self.link_split(node, marks_first.without(Marks::CODE)));

            if !blank {
                let marks = self.marks_buried_strip(node, marks, node_href);

                if !mark.wanted(marks.without(Marks::CODE), href) {
                    return split && !self.node_starts_with_word(self.link_end(first, href));
                }
            }

            node = document.node(node).sibling_next;
        }

        true
    }

    fn link_end(&self, first: u32, href: Span) -> u32 {
        assert!(first < self.document.node_count());
        assert!(href != Span::EMPTY);

        let document = self.document;
        let mut node = first;

        for _ in 0..document.node_count() {
            if node == NODE_NONE {
                break;
            }

            match document.node(node).kind {
                NodeKind::Text { href: node_href, .. } => {
                    if node_href != href {
                        break;
                    }
                }
                NodeKind::HTMLInline { .. } => {}
                NodeKind::BlockQuote
                | NodeKind::CodeBlock { .. }
                | NodeKind::Document
                | NodeKind::HardBreak
                | NodeKind::HTMLBlock { .. }
                | NodeKind::Heading { .. }
                | NodeKind::Image { .. }
                | NodeKind::List { .. }
                | NodeKind::ListItem { .. }
                | NodeKind::Paragraph
                | NodeKind::Table { .. }
                | NodeKind::TableCell { .. }
                | NodeKind::TableRow { .. }
                | NodeKind::ThematicBreak
                | NodeKind::Unused => break,
            }

            let successor = self.inline_successor(node);

            if successor != NODE_NONE {
                if document.node(successor).parent != document.node(node).parent {
                    return NODE_NONE;
                }
            }

            node = successor;
        }

        assert!(node == NODE_NONE || node < document.node_count());

        node
    }

    fn link_split(&self, node: u32, marks_first: Marks) -> bool {
        assert!(node < self.document.node_count());
        assert!(matches!(self.document.node(node).kind, NodeKind::Text { .. }));
        assert!(!marks_first.contains(Marks::CODE));

        let (marks, href) = self.text_marks(node);
        let marks = self.marks_buried_strip(node, marks, href).without(Marks::CODE);

        self.open_marks[..self.open_count as usize].iter().any(|&outer| {
            !outer.is_link() && outer.wanted(marks_first, href) && !outer.wanted(marks, href)
        })
    }

    fn tail_unclosable(&self, node: u32, mark: OpenMark) -> bool {
        assert!(node < self.document.node_count());
        assert!(mark != OpenMark::Link(Span::EMPTY));

        let NodeKind::Text { text, .. } = self.document.node(node).kind else {
            return false;
        };

        let bytes = self.document.span_bytes(text);
        let core = &bytes[whitespace_leading_length(bytes)..];

        let follows = self.tail_word_next(node, mark).is_some_and(|next| {
            let (marks, href) = self.text_marks(next);

            !mark.wanted(self.marks_buried_strip(next, marks, href).without(Marks::CODE), href)
        });

        if !follows {
            return false;
        }

        assert_ne!(core, []);

        punctuation_trailing_length(core) == core.len() || self.closer_buried(node, mark)
    }

    fn tail_word_follows(&self, node: u32, mark: OpenMark) -> bool {
        assert!(node < self.document.node_count());
        assert!(!mark.is_link());

        self.tail_word_next(node, mark).is_some_and(|next| {
            let (marks, href) = self.text_marks(next);

            !mark.wanted(marks.without(Marks::CODE), href)
        })
    }

    fn tail_word_next(&self, node: u32, mark: OpenMark) -> Option<u32> {
        assert!(node < self.document.node_count());
        assert!(mark != OpenMark::Link(Span::EMPTY));

        let document = self.document;
        let next = document.node(node).sibling_next;

        let NodeKind::Text { text, .. } = document.node(node).kind else {
            return None;
        };

        let bytes = document.span_bytes(text);

        if mark.is_link() {
            return None;
        }

        if next == NODE_NONE {
            return None;
        }

        if whitespace_leading_length(bytes) == bytes.len() {
            return None;
        }

        let NodeKind::Text { text: text_next, .. } = document.node(next).kind else {
            return None;
        };

        let word = char_after(document.span_bytes(text_next), 0)
            .is_some_and(|first| !is_unicode_whitespace(first) && !is_punctuation_char(first));

        assert!(next < document.node_count());

        word.then_some(next)
    }

    fn text_marks(&self, node: u32) -> (Marks, Span) {
        assert!(node < self.document.node_count());

        let NodeKind::Text { href, marks, .. } = self.document.node(node).kind else {
            return (Marks::NONE, Span::EMPTY);
        };

        assert!(href.end() <= self.document.text_length());

        (marks, href)
    }

    fn marks_buried_strip(&self, node: u32, marks: Marks, href: Span) -> Marks {
        assert!(self.text_marks(node) == (marks, href));

        let stripped = [OpenMark::Emphasis, OpenMark::Strikethrough, OpenMark::Strong]
            .into_iter()
            .filter(|&mark| mark.wanted(marks.without(Marks::CODE), href))
            .filter(|&mark| self.tail_word_follows(node, mark) && self.closer_buried(node, mark))
            .fold(marks, |kept, mark| kept.without(marks_of(&[mark])));

        assert!(marks.contains(stripped));
        assert!(stripped.contains(Marks::CODE) == marks.contains(Marks::CODE));

        stripped
    }

    fn closer_buried(&self, node: u32, mark: OpenMark) -> bool {
        assert!(node < self.document.node_count());
        assert!(!mark.is_link());

        let document = self.document;
        let next = document.node(node).sibling_next;

        assert!(next != NODE_NONE);

        let (
            NodeKind::Text { href, marks, .. },
            NodeKind::Text { href: href_next, marks: marks_next, .. },
        ) = (document.node(node).kind, document.node(next).kind)
        else {
            return false;
        };

        if href != href_next {
            return false;
        }

        if !marks_next.without(marks).is_empty() {
            return false;
        }

        [OpenMark::Emphasis, OpenMark::Strikethrough, OpenMark::Strong].into_iter().any(|inner| {
            inner.delimiter()[0] != mark.delimiter()[0]
                && inner.wanted(marks.without(Marks::CODE), href)
                && !inner.wanted(marks_next.without(Marks::CODE), href_next)
        })
    }

    fn link_leads(&self, node: u32, href: Span) -> bool {
        assert!(node < self.document.node_count());
        assert!(href.end() <= self.document.text_length());

        let document = self.document;
        let mut next = self.inline_successor(node);

        if href == Span::EMPTY {
            return false;
        }

        for _ in 0..document.node_count() {
            if next == NODE_NONE {
                return false;
            }

            let NodeKind::Text { href: href_next, text, .. } = document.node(next).kind else {
                return false;
            };

            let bytes = document.span_bytes(text);

            if href_next != href {
                return false;
            }

            if whitespace_leading_length(bytes) < bytes.len() {
                return true;
            }

            next = self.inline_successor(next);
        }

        assert!(next != NODE_NONE);

        false
    }

    fn break_is_space(&self, node: u32) -> bool {
        assert!(node < self.document.node_count());
        assert!(matches!(self.document.node(node).kind, NodeKind::HardBreak));

        let document = self.document;
        let parent = document.node(node).parent;

        assert!(parent < document.node_count());

        self.cell_current != NODE_NONE || !matches!(document.node(parent).kind, NodeKind::Paragraph)
    }

    fn inline_successor(&self, node: u32) -> u32 {
        let document = self.document;
        let cell = self.cell_current;

        assert!(document.node(node).kind.is_inline());

        if cell == NODE_NONE {
            return document.node(node).sibling_next;
        }

        let mut current = node;

        for _ in 0..document.node_count() {
            let first = document.node(current).child_first;
            let descends = current != node && first != NODE_NONE;

            if descends {
                current = first;
            } else {
                for _ in 0..=DEPTH_MAX {
                    if current == cell {
                        break;
                    }

                    if document.node(current).sibling_next != NODE_NONE {
                        break;
                    }

                    current = document.node(current).parent;
                }

                if current == cell {
                    return NODE_NONE;
                }

                current = document.node(current).sibling_next;
            }

            if document.node(current).kind.is_inline() {
                return current;
            }
        }

        unreachable!("cell {cell} has no successor walk end")
    }

    fn marks_close_all(&mut self) -> Result<()> {
        assert!(self.open_count <= OPEN_MARK_COUNT_MAX);

        if self.open_count == 0 {
            return Ok(());
        }

        self.marks_transition(MarksTarget::of(Marks::NONE, Span::EMPTY))?;

        assert!(self.open_count == 0);

        Ok(())
    }

    fn whitespace_flush(&mut self) -> Result<()> {
        assert!(self.whitespace_pending_length <= WHITESPACE_PENDING_BYTES_MAX);

        let length = self.whitespace_pending_length as usize;

        if length > 0 {
            self.block_start = false;
        }

        self.sink.write(&self.whitespace_pending[..length])?;
        self.whitespace_pending_length = 0;

        Ok(())
    }

    fn whitespace_settle(&mut self) -> Result<()> {
        assert!(self.open_count == 0);

        let pending = &self.whitespace_pending[..self.whitespace_pending_length as usize];
        let kept = pending.iter().rposition(|&byte| byte != b' ').map_or(0, |last| last + 1);
        self.whitespace_pending_length = u32_from_usize(kept);

        if kept > 0 {
            self.block_start = false;
        }

        self.whitespace_flush()
    }
}

fn language_word(language: &[u8]) -> &[u8] {
    let trimmed = language.trim_ascii_start();
    let word_length = trimmed.iter().position(|&byte| byte <= b' ' || byte == 0x7F);
    let word = &trimmed[..word_length.unwrap_or(trimmed.len())];

    assert!(word.len() <= language.len());
    assert!(!word.iter().any(|&byte| byte <= b' ' || byte == 0x7F));

    word
}

fn language_write(word: &[u8], sink: &mut Sink<'_>) -> Result<()> {
    let before = sink.length();

    for &byte in word {
        if matches!(byte, b'\\' | b'&') {
            sink.write_byte(b'\\')?;
        }

        sink.write_byte(byte)?;
    }

    assert!(sink.length() >= before + u32_from_usize(word.len()));

    Ok(())
}

fn byte_run_longest(bytes: impl Iterator<Item = u8>, target: u8) -> u32 {
    let mut longest = 0u32;
    let mut run = 0u32;
    let mut total = 0u32;

    for byte in bytes {
        total += 1;

        if byte == target {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }

    assert!(longest <= total);
    assert!(run <= longest);

    longest
}

const fn code_edge_is(byte: u8) -> bool {
    byte == b'`' || code_space_is(byte)
}

const fn code_space_is(byte: u8) -> bool {
    matches!(byte, b' ' | b'\n' | b'\r')
}

fn code_span_delimiters<Code: Iterator<Item = u8>>(code: impl Fn() -> Code) -> CodeDelimiters {
    let fence_length = byte_run_longest(code(), b'`') + 1;
    let all_spaces = code().all(code_space_is);

    let pad = !all_spaces
        && (code().next().is_some_and(code_edge_is) || code().last().is_some_and(code_edge_is));

    assert!(fence_length >= 1);

    CodeDelimiters { fence_length, pad }
}

fn code_span_write<Code: Iterator<Item = u8>>(
    sink: &mut Sink<'_>,
    in_table: bool,
    code: impl Fn() -> Code,
) -> Result<()> {
    let delimiters = code_span_delimiters(&code);

    assert!(delimiters.fence_length >= 1);

    sink.write_repeat(b'`', delimiters.fence_length)?;

    let opened = sink.length();
    let mut length = 0u32;

    if delimiters.pad {
        sink.write(b" ")?;
    }

    for byte in code() {
        let pipe_in_table = byte == b'|' && in_table;
        length += 1;

        if pipe_in_table {
            sink.write(b"\\|")?;
        } else if matches!(byte, b'\n' | b'\r') {
            sink.write(b" ")?;
        } else {
            sink.write_byte(byte)?;
        }
    }

    if delimiters.pad {
        sink.write(b" ")?;
    }

    sink.write_repeat(b'`', delimiters.fence_length)?;

    assert!(sink.length() >= opened + length + delimiters.fence_length);

    Ok(())
}

fn backtick_run_at(written: &[u8], start: usize) -> usize {
    assert!(start <= written.len());

    written[start..].iter().take_while(|&&byte| byte == b'`').count()
}

fn code_span_after(written: &[u8], start: usize) -> Range<usize> {
    assert!(start < written.len());
    assert!(written[start] == b'`');

    let fence = backtick_run_at(written, start);
    let mut position = start + fence;

    assert!(fence >= 1);

    for _ in 0..written.len() {
        if position >= written.len() {
            break;
        }

        let run = backtick_run_at(written, position);

        if run == fence {
            return start..position + run;
        }

        position += run.max(1);
    }

    start..written.len()
}

fn code_span_before(written: &[u8], end: usize) -> Range<usize> {
    assert!(end <= written.len());

    let fence = written[..end].iter().rev().take_while(|&&byte| byte == b'`').count();
    let mut position = end - fence;

    assert!(fence >= 1);

    for _ in 0..end {
        let run = written[..position].iter().rev().take_while(|&&byte| byte == b'`').count();
        let run_start = position - run;
        let escaped = run > 0 && !backslash_run_before(written, run_start).is_multiple_of(2);

        if run - usize::from(escaped) == fence {
            return run_start + usize::from(escaped)..end;
        }

        let Some(next) = position.checked_sub(run.max(1)) else {
            break;
        };

        position = next;
    }

    unreachable!("a code span closer at {end} has no opener of {fence} backticks")
}

fn code_span_content(written: &[u8], span: &Range<usize>) -> Range<usize> {
    assert!(span.start <= span.end);
    assert!(span.end <= written.len());

    let fence = backtick_run_at(written, span.start);
    let inner = span.start + fence..span.end - fence;
    let bytes = &written[inner.clone()];

    let strip = bytes.len() >= 2
        && bytes.first() == Some(&b' ')
        && bytes.last() == Some(&b' ')
        && !bytes.iter().all(|&byte| byte == b' ');

    assert!(inner.start <= inner.end);

    if strip { inner.start + 1..inner.end - 1 } else { inner }
}

fn marks_of(open: &[OpenMark]) -> Marks {
    let mut marks = Marks::NONE;

    assert!(open.len() <= OPEN_MARK_COUNT_MAX as usize);

    for mark in open {
        match mark {
            OpenMark::Emphasis => marks = marks.union(Marks::EMPHASIS),
            OpenMark::Link(_) => {}
            OpenMark::Strikethrough => marks = marks.union(Marks::STRIKETHROUGH),
            OpenMark::Strong => marks = marks.union(Marks::STRONG),
        }
    }

    assert!(!marks.contains(Marks::CODE));

    marks
}

fn openers_sequence(
    ordered: &[Option<OpenMark>; 4],
    open: &[OpenMark],
    fusing: Option<u8>,
    link_blocks_openers: bool,
) -> ([Option<OpenMark>; 4], u32) {
    let mut plan: [Option<OpenMark>; 4] = [None; 4];
    let mut plan_count = 0usize;
    let mut deferred: [Option<OpenMark>; 4] = [None; 4];
    let mut deferred_count = 0usize;

    for &mark in ordered.iter().flatten() {
        let fused = plan_count == 0 && fusing == Some(mark.delimiter()[0]);

        if open.contains(&mark) {
            continue;
        }

        if fused {
            continue;
        }

        let link_planned = plan[..plan_count].iter().flatten().any(|planned| planned.is_link());
        let deferring = link_blocks_openers && !link_planned && !mark.is_link();

        if deferring {
            deferred[deferred_count] = Some(mark);
            deferred_count += 1;

            continue;
        }

        plan[plan_count] = Some(mark);
        plan_count += 1;

        if mark.is_link() {
            plan[plan_count..plan_count + deferred_count]
                .copy_from_slice(&deferred[..deferred_count]);
            plan_count += deferred_count;
            deferred_count = 0;
        }
    }

    assert!(deferred_count == 0 || plan_count == 0);
    assert!(plan_count <= ordered.len());

    (plan, u32_from_usize(plan_count))
}

fn offset_after_pair_removal(offset: u32, closed: ClosedMark) -> u32 {
    assert!(closed.opener + closed.delimiter_length() <= closed.closer);
    assert!(!(closed.opener + 1..closed.opener + closed.delimiter_length()).contains(&offset));
    assert!(!(closed.closer + 1..closed.closer + closed.delimiter_length()).contains(&offset));

    let length = closed.delimiter_length();

    let removed = if offset > closed.closer {
        length * 2
    } else if offset > closed.opener {
        length
    } else {
        0
    };

    assert!(removed <= offset);

    offset - removed
}

fn offset_after_merge(offset: u32, closed: ClosedMark) -> u32 {
    assert!(closed.opener + closed.delimiter_length() <= closed.closer);
    assert!(!(closed.closer + 1..closed.closer + closed.delimiter_length()).contains(&offset));

    let removed = if offset > closed.closer { closed.delimiter_length() * 2 } else { 0 };

    assert!(removed <= offset);

    offset - removed
}

fn removals_shift(offset: u32, removals: &[(u32, u32)]) -> u32 {
    assert!(removals.iter().all(|&(start, length)| !(start + 1..start + length).contains(&offset)));

    let removed: u32 =
        removals.iter().filter(|&&(start, _)| start < offset).map(|&(_, length)| length).sum();

    assert!(removals.is_sorted_by_key(|&(start, _)| start));
    assert!(removed <= offset);

    offset - removed
}

fn underscore_fits(
    written: &[u8],
    closed: ClosedMark,
    before_closer: Option<char>,
    content_end: usize,
) -> bool {
    assert!(closed.opener < closed.closer);

    let length = closed.mark.delimiter().len();
    let opener_at = closed.opener as usize;

    assert!(opener_at + length <= content_end);
    assert!(content_end <= written.len());

    let before_opener = char_before(written, opener_at);
    let after_opener = char_after(written, opener_at + length);

    let opener_flanking = before_opener
        .is_none_or(|character| is_unicode_whitespace(character) || is_punctuation_char(character))
        && after_opener.is_some_and(|character| !is_unicode_whitespace(character));

    let closer_flanking = before_closer.is_some_and(|character| !is_unicode_whitespace(character));

    let isolated =
        before_opener != Some('_') && after_opener != Some('_') && before_closer != Some('_');

    let content = &written[opener_at + length..content_end];
    let local_length = content.iter().take_while(|&&byte| email_local_ok(byte)).count();
    let email_local = content.get(local_length) == Some(&b'@');

    opener_flanking
        && closer_flanking
        && isolated
        && !email_local
        && underscore_unescaped_absent(content)
}

fn underscore_unescaped_absent(written: &[u8]) -> bool {
    let absent = written.iter().enumerate().all(|(index, &byte)| {
        byte != b'_' || !backslash_run_before(written, index).is_multiple_of(2)
    });

    assert!(absent || written.contains(&b'_'));

    absent
}

fn text_bytes(document: &Document, node: u32) -> &[u8] {
    assert!(node < document.node_count());

    let bytes: &[u8] = match document.node(node).kind {
        NodeKind::Text { text, .. } => document.span_bytes(text),
        NodeKind::BlockQuote
        | NodeKind::CodeBlock { .. }
        | NodeKind::Document
        | NodeKind::HardBreak
        | NodeKind::Heading { .. }
        | NodeKind::HTMLBlock { .. }
        | NodeKind::HTMLInline { .. }
        | NodeKind::Image { .. }
        | NodeKind::List { .. }
        | NodeKind::ListItem { .. }
        | NodeKind::Paragraph
        | NodeKind::Table { .. }
        | NodeKind::TableCell { .. }
        | NodeKind::TableRow { .. }
        | NodeKind::ThematicBreak
        | NodeKind::Unused => &[],
    };

    assert!(bytes.len() <= document.text_length() as usize);

    bytes
}

fn backslash_run_before(written: &[u8], index: usize) -> usize {
    assert!(index <= written.len());

    let run = written[..index].iter().rev().take_while(|&&byte| byte == b'\\').count();

    assert!(run <= index);

    run
}

fn list_number_before(written: &[u8], line_first: Option<u32>) -> bool {
    assert!(line_first.is_none_or(|first| first as usize <= written.len()));

    let Some(first) = line_first else {
        return false;
    };

    let line = &written[first as usize..];
    let digits = (1..=LIST_START_DIGIT_COUNT_MAX).contains(&u32_from_usize(line.len()));

    digits && line.iter().all(u8::is_ascii_digit)
}

fn whitespace_leading_length(text: &[u8]) -> usize {
    let mut length = 0usize;

    for _ in 0..text.len() {
        let Some(character) =
            char_after(text, length).filter(|&character| is_unicode_whitespace(character))
        else {
            break;
        };

        length += character.len_utf8();
    }

    assert!(length <= text.len());

    length
}

fn whitespace_trailing_length(text: &[u8]) -> usize {
    let mut length = 0usize;

    for _ in 0..text.len() {
        let Some(character) = char_before(text, text.len() - length)
            .filter(|&character| is_unicode_whitespace(character))
        else {
            break;
        };

        length += character.len_utf8();
    }

    assert!(length <= text.len());

    length
}

fn autolink_scheme_before(written: &[u8]) -> bool {
    let scheme =
        written.ends_with(b"http") || written.ends_with(b"https") || written.ends_with(b"ftp");

    assert!(!scheme || written.len() >= 3);

    scheme
}

fn text_escape(text: &[u8], sink: &mut Sink<'_>, context: TextContext) -> Result<()> {
    assert!(!context.line_start || context.block != TextBlock::Cell);

    text_escape_range(text, 0..text.len(), sink, context)
}

fn punctuation_trailing_length(text: &[u8]) -> usize {
    let mut length = 0usize;

    for _ in 0..text.len() {
        let Some(character) = char_before(text, text.len() - length)
            .filter(|&candidate| is_punctuation_char(candidate))
        else {
            break;
        };

        length += character.len_utf8();
    }

    assert!(length <= text.len());

    length
}

fn text_escape_range(
    text: &[u8],
    range: Range<usize>,
    sink: &mut Sink<'_>,
    context: TextContext,
) -> Result<()> {
    assert!(range.end <= text.len());
    assert!(range.start <= range.end);
    assert!(!context.line_start || context.block != TextBlock::Cell);

    let before = sink.length();
    let length = range.len();
    let written_last = sink.written().last().copied();

    for index in range {
        let byte = text[index];
        let previous = if index == 0 { written_last } else { Some(text[index - 1]) };
        let next = text.get(index + 1).copied().or(context.following);
        let line_leading = context.line_start && index == 0;

        let escape = match byte {
            b'\\' | b'*' | b'`' | b'[' | b']' | b'~' | b'<' => true,
            b'>' | b'+' | b'-' | b'=' | b'|' if line_leading => true,
            b':' if line_leading => next == Some(b'-'),
            b'_' => !previous.is_some_and(|candidate| candidate.is_ascii_alphanumeric()),
            b'|' => context.block == TextBlock::Cell,
            b'&' => entity_like_across(&text[index..], context.lookahead),
            b'!' => text.get(index + 1) == Some(&b'['),
            b'@' => {
                !context.in_link
                    && previous.is_some_and(email_local_ok)
                    && next.is_some_and(email_domain_ok)
            }
            b':' => {
                !context.in_link && autolink_scheme_before(sink.written()) && next == Some(b'/')
            }
            b'#' => {
                line_leading
                    || (context.block == TextBlock::Heading
                        && previous.is_none_or(|candidate| {
                            matches!(candidate, b' ' | b'\t' | b'\n' | b'\r')
                        }))
            }
            b'.' => {
                list_number_before(sink.written(), context.line_first)
                    || (!context.in_link && sink.written().ends_with(b"www"))
            }
            b')' => list_number_before(sink.written(), context.line_first),
            _ => false,
        };

        if escape {
            sink.write_byte(b'\\')?;
        }

        if matches!(byte, b'\n' | b'\r') {
            sink.write_byte(b' ')?;
        } else {
            sink.write_byte(byte)?;
        }
    }

    assert!(sink.length() >= before + u32_from_usize(length));

    Ok(())
}

fn entity_like_across(rest: &[u8], lookahead: Lookahead) -> bool {
    assert!(usize::from(lookahead.length) <= lookahead.bytes.len());

    let mut window = [0u8; ENTITY_WINDOW_BYTES as usize];
    let own = rest.len().min(window.len());
    let extra = (window.len() - own).min(usize::from(lookahead.length));

    window[..own].copy_from_slice(&rest[..own]);
    window[own..own + extra].copy_from_slice(&lookahead.bytes[..extra]);

    assert!(own + extra <= window.len());

    entity_like(&window[..own + extra])
}

fn entity_like(rest: &[u8]) -> bool {
    assert!(rest.first() == Some(&b'&'));

    let window = &rest[..rest.len().min(ENTITY_WINDOW_BYTES as usize)];

    let Some(semicolon) = window.iter().position(|&byte| byte == b';') else {
        return false;
    };

    assert!(semicolon >= 1);

    semicolon > 1
        && rest[1..semicolon].iter().all(|&byte| byte.is_ascii_alphanumeric() || byte == b'#')
}

fn url_escape(url: &[u8], sink: &mut Sink<'_>) -> Result<()> {
    let before = sink.length();
    let angle = url.iter().any(|&byte| url_angle_needs(byte));

    if angle {
        sink.write_byte(b'<')?;
    }

    for (index, &byte) in url.iter().enumerate() {
        match byte {
            b'&' if entity_like(&url[index..]) => sink.write(b"\\&")?,
            b'(' | b')' | b'<' | b'>' | b'\\' | b'|' => {
                sink.write_byte(b'\\')?;
                sink.write_byte(byte)?;
            }
            b'\n' | b'\r' => {}
            _ => sink.write_byte(byte)?,
        }
    }

    if angle {
        sink.write_byte(b'>')?;
    }

    assert!(sink.length() >= before + u32::from(angle) * 2);
    assert!(sink.length() - before >= u32_from_usize(url_line_free_length(url)));

    Ok(())
}

fn url_line_free_length(url: &[u8]) -> usize {
    url.iter().filter(|&&byte| byte != b'\n' && byte != b'\r').count()
}

const fn url_angle_needs(byte: u8) -> bool {
    matches!(byte, b' ' | 0x00..=0x09 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F)
}
