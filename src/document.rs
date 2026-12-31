use crate::error::{Error, Result};
use core::fmt;

pub const DEPTH_MAX: u8 = 32;
pub const HEADING_LEVEL_MAX: u8 = 6;
const HREF_SHARED_SKIP_MAX: u32 = 64;
pub const NODE_COUNT_MAX: u32 = 1 << 16;
pub const NODE_NONE: u32 = 0;
pub const NODE_ROOT: u32 = 0;
pub const TABLE_COLSPAN_MAX: u32 = 64;
pub const TEXT_BYTES_MAX: u32 = 1 << 22;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub length: u32,
    pub offset: u32,
}

impl Span {
    pub const EMPTY: Self = Self { length: 0, offset: 0 };

    #[must_use]
    pub const fn end(self) -> u32 {
        let end = self.offset + self.length;

        assert!(end >= self.offset);

        end
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.length == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextRun {
    pub href: Span,
    pub marks: Marks,
    pub text: Span,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    bits: u8,
}

impl Marks {
    const ALL: Self = Self {
        bits: Self::CODE.bits | Self::EMPHASIS.bits | Self::STRIKETHROUGH.bits | Self::STRONG.bits,
    };

    pub const CODE: Self = Self { bits: 1 << 3 };
    pub const EMPHASIS: Self = Self { bits: 1 << 1 };
    pub const NONE: Self = Self { bits: 0 };
    pub const STRIKETHROUGH: Self = Self { bits: 1 << 2 };
    pub const STRONG: Self = Self { bits: 1 << 0 };

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        assert!(other.bits & !Self::ALL.bits == 0);

        self.bits & other.bits == other.bits
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.bits == 0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        assert!(other.bits & !Self::ALL.bits == 0);

        Self { bits: self.bits | other.bits }
    }

    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        assert!(other.bits & !Self::ALL.bits == 0);

        Self { bits: self.bits & !other.bits }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Alignment {
    Center,
    Left,
    #[default]
    None,
    Right,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskState {
    Checked,
    #[default]
    None,
    Unchecked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NodeKind {
    Unused = 0,
    BlockQuote,
    CodeBlock { language: Span },
    Document,
    HardBreak,
    Heading { level: u8 },
    HTMLBlock { text: Span },
    HTMLInline { text: Span },
    Image { alternative: Span, href: Span, url: Span },
    List { ordered: bool, start: u32, tight: bool },
    ListItem { task: TaskState },
    Paragraph,
    Table { column_count: u32 },
    TableCell { alignment: Alignment, colspan: u32, header: bool },
    TableRow { header: bool },
    Text { href: Span, marks: Marks, text: Span },
    ThematicBreak,
}

impl NodeKind {
    #[must_use]
    pub const fn is_block(self) -> bool {
        matches!(
            self,
            Self::BlockQuote
                | Self::CodeBlock { .. }
                | Self::Heading { .. }
                | Self::HTMLBlock { .. }
                | Self::List { .. }
                | Self::ListItem { .. }
                | Self::Paragraph
                | Self::Table { .. }
                | Self::TableCell { .. }
                | Self::TableRow { .. }
                | Self::ThematicBreak,
        )
    }

    #[must_use]
    pub const fn is_flow(self) -> bool {
        matches!(
            self,
            Self::BlockQuote
                | Self::CodeBlock { .. }
                | Self::Heading { .. }
                | Self::HTMLBlock { .. }
                | Self::List { .. }
                | Self::Paragraph
                | Self::Table { .. }
                | Self::ThematicBreak,
        )
    }

    #[must_use]
    pub const fn is_inline(self) -> bool {
        matches!(
            self,
            Self::HardBreak | Self::HTMLInline { .. } | Self::Image { .. } | Self::Text { .. },
        )
    }

    const fn child_allowed(self, child: Self) -> bool {
        assert!(child.is_well_formed());

        match self {
            Self::BlockQuote | Self::Document | Self::ListItem { .. } => child.is_flow(),
            Self::TableCell { .. } => child.is_flow() || child.is_inline(),
            Self::List { .. } => matches!(child, Self::ListItem { .. }),
            Self::Table { .. } => matches!(child, Self::TableRow { .. }),
            Self::TableRow { .. } => matches!(child, Self::TableCell { .. }),
            Self::Heading { .. } | Self::Paragraph => child.is_inline(),
            Self::CodeBlock { .. } => {
                matches!(child, Self::Text { href: Span::EMPTY, marks, .. } if marks.is_empty())
            }
            Self::HardBreak
            | Self::HTMLBlock { .. }
            | Self::HTMLInline { .. }
            | Self::Image { .. }
            | Self::Text { .. }
            | Self::ThematicBreak
            | Self::Unused => false,
        }
    }

    const fn is_well_formed(self) -> bool {
        match self {
            Self::Heading { level } => level >= 1 && level <= HEADING_LEVEL_MAX,
            Self::TableCell { colspan, .. } => colspan >= 1,
            Self::Unused | Self::Document => false,
            Self::BlockQuote
            | Self::CodeBlock { .. }
            | Self::HardBreak
            | Self::HTMLBlock { .. }
            | Self::HTMLInline { .. }
            | Self::Image { .. }
            | Self::List { .. }
            | Self::ListItem { .. }
            | Self::Paragraph
            | Self::Table { .. }
            | Self::TableRow { .. }
            | Self::Text { .. }
            | Self::ThematicBreak => true,
        }
    }

    const fn spans(self) -> [Span; 3] {
        match self {
            Self::CodeBlock { language } => [language, Span::EMPTY, Span::EMPTY],
            Self::HTMLBlock { text } | Self::HTMLInline { text } => {
                [text, Span::EMPTY, Span::EMPTY]
            }
            Self::Image { alternative, href, url } => [alternative, href, url],
            Self::Text { href, text, .. } => [href, text, Span::EMPTY],
            Self::BlockQuote
            | Self::Document
            | Self::HardBreak
            | Self::Heading { .. }
            | Self::List { .. }
            | Self::ListItem { .. }
            | Self::Paragraph
            | Self::Table { .. }
            | Self::TableCell { .. }
            | Self::TableRow { .. }
            | Self::ThematicBreak
            | Self::Unused => [Span::EMPTY; 3],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub child_first: u32,
    pub child_last: u32,
    pub depth: u8,
    pub kind: NodeKind,
    pub parent: u32,
    pub sibling_next: u32,
}

impl Node {
    pub const UNUSED: Self = Self {
        child_first: NODE_NONE,
        child_last: NODE_NONE,
        depth: 0,
        kind: NodeKind::Unused,
        parent: NODE_NONE,
        sibling_next: NODE_NONE,
    };
}

pub struct Document {
    node_count: u32,
    nodes: [Node; NODE_COUNT_MAX as usize],
    text: [u8; TEXT_BYTES_MAX as usize],
    text_length: u32,
}

impl Document {
    pub const EMPTY: Self = Self {
        node_count: 0,
        nodes: [Node::UNUSED; NODE_COUNT_MAX as usize],
        text: [0; TEXT_BYTES_MAX as usize],
        text_length: 0,
    };

    pub fn reset(&mut self) {
        self.node_count = 1;
        self.text_length = 1;
        self.text[0] = 0;
        self.nodes[NODE_ROOT as usize] = Node { kind: NodeKind::Document, ..Node::UNUSED };

        assert!(self.node(NODE_ROOT).kind == NodeKind::Document);
        assert!(self.node(NODE_ROOT).depth == 0);
    }

    #[must_use]
    pub fn children(&self, index: u32) -> Children {
        assert!(index < self.node_count);

        Children { next: self.nodes[index as usize].child_first, remaining: self.node_count }
    }

    #[must_use]
    pub fn node(&self, index: u32) -> &Node {
        assert!(self.node_count >= 1);
        assert!(index < self.node_count);

        &self.nodes[index as usize]
    }

    pub fn node_mut(&mut self, index: u32) -> &mut Node {
        assert!(self.node_count >= 1);
        assert!(index < self.node_count);

        &mut self.nodes[index as usize]
    }

    fn href_shared(&self, parent: u32, href: Span) -> Span {
        assert!(parent < self.node_count);
        assert!(href.end() <= self.text_length);

        let shared = self.href_continued(parent, href).unwrap_or(href);
        let pair = HrefPair { first: self.span_bytes(shared), second: self.span_bytes(href) };

        assert!(href_same(pair));
        assert!((shared == Span::EMPTY) == (href == Span::EMPTY));

        shared
    }

    pub(crate) fn href_continued(&self, parent: u32, href: Span) -> Option<Span> {
        assert!(parent < self.node_count);
        assert!(href.end() <= self.text_length);

        if href == Span::EMPTY {
            return None;
        }

        let last = self.nodes[parent as usize].child_last;

        if last == NODE_NONE {
            return None;
        }

        let mut node = last;

        for _ in 0..HREF_SHARED_SKIP_MAX {
            let previous = &self.nodes[node as usize];

            match previous.kind {
                NodeKind::Text { href: href_last, .. }
                | NodeKind::Image { href: href_last, .. } => {
                    let pair = HrefPair {
                        first: self.span_bytes(href_last),
                        second: self.span_bytes(href),
                    };

                    let same = href_same(pair);

                    return (same && href_last != Span::EMPTY).then_some(href_last);
                }
                NodeKind::HardBreak | NodeKind::HTMLInline { .. } => {}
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
                | NodeKind::Unused => return None,
            }

            if node == self.nodes[parent as usize].child_first {
                return None;
            }

            let before = node - 1;

            if self.nodes[before as usize].parent != parent {
                return None;
            }

            node = before;
        }

        None
    }

    pub fn node_append(&mut self, parent: u32, kind: NodeKind) -> Result<u32> {
        assert!(self.node_count >= 1);
        assert!(self.node_count <= NODE_COUNT_MAX);
        assert!(parent < self.node_count);
        assert!(kind.is_well_formed());

        let depth = self.nodes[parent as usize].depth + 1;

        if depth > DEPTH_MAX {
            return Err(Error::DepthExceeded { depth_max: DEPTH_MAX });
        }

        if self.node_count == NODE_COUNT_MAX {
            return Err(Error::NodeCapacity { node_count_max: NODE_COUNT_MAX });
        }

        let kind = if let NodeKind::Text { href, marks, text } = kind {
            let href = self.href_shared(parent, href);

            self.link_empty_absorb(parent, href);

            NodeKind::Text { href, marks, text }
        } else {
            kind
        };

        let index = self.node_count;
        self.node_count += 1;
        self.nodes[index as usize] = Node { depth, kind, parent, ..Node::UNUSED };

        let previous = self.nodes[parent as usize].child_last;

        if previous == NODE_NONE {
            self.nodes[parent as usize].child_first = index;
        } else {
            self.nodes[previous as usize].sibling_next = index;
        }

        self.nodes[parent as usize].child_last = index;

        assert!(index != NODE_NONE);
        assert!(self.nodes[index as usize].sibling_next == NODE_NONE);
        assert!(self.nodes[parent as usize].child_first != NODE_NONE);

        Ok(index)
    }

    pub fn well_formed(&self) -> Result<()> {
        self.invariant_violation().map_or(Ok(()), |node| Err(Error::DocumentMalformed { node }))
    }

    #[must_use]
    pub fn invariant_violation(&self) -> Option<u32> {
        if self.node_count == 0 {
            return Some(NODE_ROOT);
        }

        if self.nodes[NODE_ROOT as usize].kind != NodeKind::Document {
            return Some(NODE_ROOT);
        }

        if self.nodes[NODE_ROOT as usize].sibling_next != NODE_NONE {
            return Some(NODE_ROOT);
        }

        if !self.links_hold(NODE_ROOT) {
            return Some(NODE_ROOT);
        }

        (1..self.node_count).find(|&index| !self.node_is_well_placed(index))
    }

    #[must_use]
    pub fn links_distinct(&self) -> bool {
        (0..self.node_count).all(|parent| self.links_distinct_in(parent))
    }

    fn links_distinct_in(&self, parent: u32) -> bool {
        assert!(parent < self.node_count);

        let mut child = self.nodes[parent as usize].child_first;
        let mut previous = Span::EMPTY;

        for _ in 0..self.node_count {
            if child == NODE_NONE {
                return true;
            }

            let node = self.nodes[child as usize];

            let href = match node.kind {
                NodeKind::Text { href, .. } | NodeKind::Image { href, .. } => href,
                NodeKind::HardBreak | NodeKind::HTMLInline { .. } => previous,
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
                | NodeKind::Unused => return true,
            };

            let repeated = href != Span::EMPTY && href != previous && self.link_seen(child, href);

            if repeated {
                return false;
            }

            previous = href;
            child = node.sibling_next;
        }

        true
    }

    fn link_empty_absorb(&mut self, parent: u32, href: Span) {
        assert!(parent < self.node_count);
        assert!(href.end() <= self.text_length);

        if href == Span::EMPTY {
            return;
        }

        let last = self.nodes[parent as usize].child_last;

        if last == NODE_NONE {
            return;
        }

        if last + 1 != self.node_count {
            return;
        }

        let NodeKind::Text { href: href_last, text, .. } = self.nodes[last as usize].kind else {
            return;
        };

        let absorbed = text.is_empty() && href_last == href;

        if absorbed {
            self.node_pop_last(parent);
        }

        assert!(!absorbed || self.nodes[parent as usize].child_last != last);
    }

    fn link_seen(&self, until: u32, href: Span) -> bool {
        assert!(until < self.node_count);
        assert!(until != NODE_ROOT);
        assert!(href != Span::EMPTY);

        let parent = self.nodes[until as usize].parent;
        let mut child = self.nodes[parent as usize].child_first;

        for _ in 0..self.node_count {
            if child == until {
                return false;
            }

            if child == NODE_NONE {
                return false;
            }

            let node = self.nodes[child as usize];
            child = node.sibling_next;

            let (NodeKind::Text { href: seen, .. } | NodeKind::Image { href: seen, .. }) =
                node.kind
            else {
                continue;
            };

            if seen == href {
                return true;
            }
        }

        false
    }

    fn links_hold(&self, index: u32) -> bool {
        assert!(index < self.node_count);

        let node = self.nodes[index as usize];
        let count = self.node_count;
        let sibling = node.sibling_next;
        let first = node.child_first;
        let last = node.child_last;

        let sibling_holds = sibling == NODE_NONE
            || (sibling > index
                && sibling < count
                && self.nodes[sibling as usize].parent == node.parent);

        if !sibling_holds {
            return false;
        }

        if first == NODE_NONE {
            return last == NODE_NONE;
        }

        let child_first_holds =
            first > index && first < count && self.nodes[first as usize].parent == index;

        let child_last_holds = last >= first
            && last < count
            && self.nodes[last as usize].parent == index
            && self.nodes[last as usize].sibling_next == NODE_NONE;

        child_first_holds && child_last_holds
    }

    fn node_is_well_placed(&self, index: u32) -> bool {
        assert!(index >= 1);
        assert!(index < self.node_count);

        let node = self.nodes[index as usize];

        if node.parent >= index {
            return false;
        }

        if !self.links_hold(index) {
            return false;
        }

        if !node.kind.is_well_formed() {
            return false;
        }

        let spans_inside = node.kind.spans().iter().all(|span| {
            span.offset.checked_add(span.length).is_some_and(|end| end <= self.text_length)
        });

        if !spans_inside {
            return false;
        }

        let parent = self.nodes[node.parent as usize];
        let sibling_first = self.nodes[parent.child_first as usize].kind;

        let shape_holds = node.depth == parent.depth + 1
            && parent.kind.child_allowed(node.kind)
            && sibling_first.is_inline() == node.kind.is_inline();

        if !shape_holds {
            return false;
        }

        match node.kind {
            NodeKind::List { .. } | NodeKind::Table { .. } => node.child_first != NODE_NONE,
            NodeKind::TableRow { .. } => {
                let NodeKind::Table { column_count } = parent.kind else {
                    return false;
                };

                self.row_width(index) <= column_count
            }
            NodeKind::BlockQuote
            | NodeKind::CodeBlock { .. }
            | NodeKind::Document
            | NodeKind::HardBreak
            | NodeKind::Heading { .. }
            | NodeKind::HTMLBlock { .. }
            | NodeKind::HTMLInline { .. }
            | NodeKind::Image { .. }
            | NodeKind::ListItem { .. }
            | NodeKind::Paragraph
            | NodeKind::TableCell { .. }
            | NodeKind::Text { .. }
            | NodeKind::ThematicBreak
            | NodeKind::Unused => true,
        }
    }

    #[must_use]
    pub fn row_width(&self, row: u32) -> u32 {
        assert!(row < self.node_count);
        assert!(matches!(self.node(row).kind, NodeKind::TableRow { .. }));

        let mut cells = self.children(row);
        let mut width: u32 = 0;

        for _ in 0..self.node_count {
            let Some(cell) = cells.next(self) else {
                break;
            };

            if let NodeKind::TableCell { colspan, .. } = self.node(cell).kind {
                assert!(colspan >= 1);

                width = width.saturating_add(colspan);
            }
        }

        width
    }

    pub fn table_finish(&mut self, table: u32) {
        assert!(table < self.node_count);
        assert!(matches!(self.node(table).kind, NodeKind::Table { .. }));

        let mut rows = self.children(table);
        let mut column_count: u32 = 0;

        for _ in 0..self.node_count {
            let Some(row) = rows.next(self) else {
                break;
            };

            column_count = column_count.max(self.row_width(row));
        }

        self.node_mut(table).kind = NodeKind::Table { column_count };
    }

    #[must_use]
    pub const fn node_count(&self) -> u32 {
        self.node_count
    }

    pub fn node_pop_last(&mut self, parent: u32) {
        assert!(self.node_count >= 2);
        assert!(parent < self.node_count);

        let index = self.node_count - 1;

        assert!(self.nodes[index as usize].parent == parent);
        assert!(self.nodes[index as usize].child_first == NODE_NONE);
        assert!(self.nodes[parent as usize].child_last == index);

        let mut previous = NODE_NONE;
        let mut current = self.nodes[parent as usize].child_first;

        for _ in 0..self.node_count {
            if current == index {
                break;
            }

            previous = current;
            current = self.nodes[current as usize].sibling_next;
        }

        assert!(current == index);

        if previous == NODE_NONE {
            self.nodes[parent as usize].child_first = NODE_NONE;
        } else {
            self.nodes[previous as usize].sibling_next = NODE_NONE;
        }

        self.nodes[parent as usize].child_last = previous;
        self.nodes[index as usize] = Node::UNUSED;
        self.node_count = index;

        assert!(self.node_count >= 1);
    }

    #[must_use]
    pub fn span_bytes(&self, span: Span) -> &[u8] {
        assert!(span.end() <= self.text_length);

        &self.text[span.offset as usize..span.end() as usize]
    }

    pub fn text_append(&mut self, bytes: &[u8]) -> Result<Span> {
        assert!(self.text_length >= 1);
        assert!(self.text_length <= TEXT_BYTES_MAX);

        let offset = self.text_length;

        let Ok(length) = u32::try_from(bytes.len()) else {
            return Err(Error::TextCapacity { capacity_bytes: TEXT_BYTES_MAX });
        };

        if length > TEXT_BYTES_MAX - offset {
            return Err(Error::TextCapacity { capacity_bytes: TEXT_BYTES_MAX });
        }

        self.text[offset as usize..(offset + length) as usize].copy_from_slice(bytes);
        self.text_length += length;

        assert!(self.text_length == offset + length);

        Ok(Span { length, offset })
    }

    pub fn text_extend(&mut self, span: &mut Span, bytes: &[u8]) -> Result<()> {
        assert!(span.end() == self.text_length);

        let appended = self.text_append(bytes)?;
        span.length += appended.length;

        assert!(span.end() == self.text_length);

        Ok(())
    }

    #[must_use]
    pub const fn text_length(&self) -> u32 {
        self.text_length
    }

    pub fn text_copy_to_tail(&mut self, span: Span) -> Result<Span> {
        assert!(span.end() <= self.text_length);
        assert!(self.text_length <= TEXT_BYTES_MAX);

        let offset = self.text_length;

        if span.length > TEXT_BYTES_MAX - offset {
            return Err(Error::TextCapacity { capacity_bytes: TEXT_BYTES_MAX });
        }

        let source = span.offset as usize..span.end() as usize;

        self.text.copy_within(source, offset as usize);
        self.text_length += span.length;

        assert!(self.text_length == offset + span.length);

        Ok(Span { length: span.length, offset })
    }

    pub fn text_node_place(&mut self, parent: u32, run: TextRun) -> Result<()> {
        assert!(parent < self.node_count);
        assert!(run.text.end() <= self.text_length);
        assert!(run.href.end() <= self.text_length);

        let TextRun { marks, text, .. } = run;
        let href = self.href_shared(parent, run.href);

        if text.is_empty() {
            return Ok(());
        }

        self.link_empty_absorb(parent, href);

        let last = self.node(parent).child_last;

        if last != NODE_NONE {
            let kind_last = self.node(last).kind;

            if let NodeKind::Text { href: href_last, marks: marks_last, text: text_last } =
                kind_last
            {
                let contiguous = text_last.end() == text.offset;
                let mergeable = contiguous && marks_last == marks && href_last == href;

                if mergeable {
                    let merged =
                        Span { length: text_last.length + text.length, offset: text_last.offset };

                    self.node_mut(last).kind = NodeKind::Text { href, marks, text: merged };

                    return Ok(());
                }
            }
        }

        self.node_append(parent, NodeKind::Text { href, marks, text })?;

        Ok(())
    }

    pub fn text_push(&mut self, byte: u8) -> Result<()> {
        assert!(self.text_length >= 1);

        if self.text_length == TEXT_BYTES_MAX {
            return Err(Error::TextCapacity { capacity_bytes: TEXT_BYTES_MAX });
        }

        self.text[self.text_length as usize] = byte;
        self.text_length += 1;

        assert!(self.text_length <= TEXT_BYTES_MAX);

        Ok(())
    }
}

impl fmt::Debug for Document {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Document")
            .field("node_count", &self.node_count)
            .field("text_length", &self.text_length)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Children {
    next: u32,
    remaining: u32,
}

impl Children {
    pub fn next(&mut self, document: &Document) -> Option<u32> {
        assert!(document.node_count() >= 1);

        if self.next == NODE_NONE {
            return None;
        }

        assert!(self.remaining > 0);
        self.remaining -= 1;

        let index = self.next;
        self.next = document.node(index).sibling_next;

        assert!(index != NODE_NONE);

        Some(index)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalkEvent {
    Enter(u32),
    Leave(u32),
}

#[derive(Clone, Copy, Debug)]
pub struct Walk {
    current: u32,
    done: bool,
    entering: bool,
    remaining: u32,
    root: u32,
}

impl Walk {
    #[must_use]
    pub fn new(document: &Document, root: u32) -> Self {
        assert!(document.node_count() >= 1);
        assert!(root < document.node_count());

        Self {
            current: root,
            done: false,
            entering: true,
            remaining: document.node_count() * 2,
            root,
        }
    }

    pub fn next(&mut self, document: &Document) -> Option<WalkEvent> {
        assert!(self.root < document.node_count());

        if self.done {
            return None;
        }

        assert!(self.remaining > 0);
        self.remaining -= 1;

        let event = if self.entering {
            WalkEvent::Enter(self.current)
        } else {
            WalkEvent::Leave(self.current)
        };

        let node = document.node(self.current);

        if self.entering {
            if node.child_first == NODE_NONE {
                self.entering = false;
            } else {
                self.current = node.child_first;
            }
        } else if self.current == self.root {
            self.done = true;
        } else if node.sibling_next == NODE_NONE {
            self.current = node.parent;
        } else {
            self.current = node.sibling_next;
            self.entering = true;
        }

        Some(event)
    }

    pub fn skip_children(&mut self, document: &Document) {
        assert!(!self.done);
        assert!(self.current < document.node_count());

        if self.entering {
            let parent = document.node(self.current).parent;
            self.current = parent;
            self.entering = false;
        }

        assert!(!self.entering);
    }
}

#[derive(Clone, Copy, Debug)]
struct HrefPair<'a> {
    first: &'a [u8],
    second: &'a [u8],
}

fn href_line_free(href: &[u8]) -> impl Iterator<Item = u8> + '_ {
    href.iter().copied().filter(|&byte| byte != b'\n' && byte != b'\r')
}

fn href_same(pair: HrefPair<'_>) -> bool {
    assert!(pair.first.len() <= TEXT_BYTES_MAX as usize);
    assert!(pair.second.len() <= TEXT_BYTES_MAX as usize);

    let HrefPair { first, second } = pair;
    let same = href_line_free(first).eq(href_line_free(second));

    assert!(same || first != second);
    assert!(!same || href_line_free(first).count() == href_line_free(second).count());

    same
}

#[cfg(test)]
mod tests {
    use super::{
        DEPTH_MAX,
        HrefPair,
        Marks,
        NODE_NONE,
        NODE_ROOT,
        NodeKind,
        Span,
        TextRun,
        Walk,
        WalkEvent,
        href_same,
    };
    use crate::error::Error;
    use crate::test_support::with_document;

    #[test]
    fn href_same_ignores_only_line_endings() {
        assert!(href_same(HrefPair { first: b"\r\n", second: b"\n" }));
        assert!(href_same(HrefPair { first: b"\r\n", second: b"" }));
        assert!(href_same(HrefPair { first: b"https://a\n.b", second: b"https://a.b" }));
        assert!(!href_same(HrefPair { first: b"https://a.b", second: b"https://a.c" }));
        assert!(!href_same(HrefPair { first: b"a b", second: b"ab" }));
        assert!(!href_same(HrefPair { first: b"\t", second: b"" }));
    }

    #[test]
    fn append_links_siblings_and_children() {
        with_document(|document| {
            let paragraph = document.node_append(NODE_ROOT, NodeKind::Paragraph).unwrap();
            let text = document.text_append(b"hello").unwrap();
            let kind = NodeKind::Text { href: Span::EMPTY, marks: Marks::NONE, text };
            let first = document.node_append(paragraph, kind).unwrap();
            let second = document.node_append(paragraph, NodeKind::HardBreak).unwrap();

            assert_eq!(document.node(NODE_ROOT).child_first, paragraph);
            assert_eq!(document.node(paragraph).child_first, first);
            assert_eq!(document.node(paragraph).child_last, second);
            assert_eq!(document.node(first).sibling_next, second);
            assert_eq!(document.node(second).depth, 2);
            assert_eq!(document.span_bytes(text), b"hello");
        });
    }

    #[test]
    fn walk_visits_enter_then_leave() {
        with_document(|document| {
            let paragraph = document.node_append(NODE_ROOT, NodeKind::Paragraph).unwrap();
            let hard_break = document.node_append(paragraph, NodeKind::HardBreak).unwrap();
            let rule = document.node_append(NODE_ROOT, NodeKind::ThematicBreak).unwrap();

            let expected = [
                WalkEvent::Enter(NODE_ROOT),
                WalkEvent::Enter(paragraph),
                WalkEvent::Enter(hard_break),
                WalkEvent::Leave(hard_break),
                WalkEvent::Leave(paragraph),
                WalkEvent::Enter(rule),
                WalkEvent::Leave(rule),
                WalkEvent::Leave(NODE_ROOT),
            ];

            let mut walk = Walk::new(document, NODE_ROOT);

            for event in expected {
                let seen = walk.next(document);

                assert_eq!(seen, Some(event));
            }

            let seen = walk.next(document);

            assert_eq!(seen, None);
        });
    }

    #[test]
    fn walk_skip_children_leaves_subtree() {
        with_document(|document| {
            let paragraph = document.node_append(NODE_ROOT, NodeKind::Paragraph).unwrap();

            document.node_append(paragraph, NodeKind::HardBreak).unwrap();
            let rule = document.node_append(NODE_ROOT, NodeKind::ThematicBreak).unwrap();
            let mut walk = Walk::new(document, NODE_ROOT);
            let root_enter = walk.next(document);
            let paragraph_enter = walk.next(document);

            assert_eq!(root_enter, Some(WalkEvent::Enter(NODE_ROOT)));
            assert_eq!(paragraph_enter, Some(WalkEvent::Enter(paragraph)));

            walk.skip_children(document);

            let paragraph_leave = walk.next(document);
            let rule_enter = walk.next(document);

            assert_eq!(paragraph_leave, Some(WalkEvent::Leave(paragraph)));
            assert_eq!(rule_enter, Some(WalkEvent::Enter(rule)));
        });
    }

    #[test]
    fn depth_is_bounded() {
        with_document(|document| {
            let mut parent = NODE_ROOT;

            for _ in 0..DEPTH_MAX {
                parent = document.node_append(parent, NodeKind::BlockQuote).unwrap();
            }

            let appended = document.node_append(parent, NodeKind::BlockQuote);

            assert_eq!(appended, Err(Error::DepthExceeded { depth_max: DEPTH_MAX }));
        });
    }

    #[test]
    fn text_nodes_merge_only_when_contiguous_and_alike() {
        with_document(|document| {
            let paragraph = document.node_append(NODE_ROOT, NodeKind::Paragraph).unwrap();
            let first = document.text_append(b"ab").unwrap();

            document
                .text_node_place(
                    paragraph,
                    TextRun { href: Span::EMPTY, marks: Marks::NONE, text: first },
                )
                .unwrap();

            let second = document.text_append(b"cd").unwrap();

            document
                .text_node_place(
                    paragraph,
                    TextRun { href: Span::EMPTY, marks: Marks::NONE, text: second },
                )
                .unwrap();

            let third = document.text_append(b"ef").unwrap();

            document
                .text_node_place(
                    paragraph,
                    TextRun { href: Span::EMPTY, marks: Marks::STRONG, text: third },
                )
                .unwrap();

            let merged = document.node(paragraph).child_first;

            let NodeKind::Text { text, .. } = document.node(merged).kind else {
                panic!("first child is text");
            };

            assert_eq!(document.span_bytes(text), b"abcd");
            assert_eq!(document.node(merged).sibling_next, document.node(paragraph).child_last);
            assert_eq!(document.node_count(), 4);
        });
    }

    #[test]
    fn links_out_of_order_are_malformed() {
        with_document(|document| {
            let paragraph = document.node_append(NODE_ROOT, NodeKind::Paragraph).unwrap();
            let first = document.node_append(paragraph, NodeKind::HardBreak).unwrap();
            let second = document.node_append(paragraph, NodeKind::HardBreak).unwrap();

            assert_eq!(document.well_formed(), Ok(()));

            document.node_mut(first).sibling_next = first;

            assert_eq!(document.well_formed(), Err(Error::DocumentMalformed { node: first }));

            document.node_mut(first).sibling_next = second;
            document.node_mut(paragraph).child_last = first;

            assert_eq!(document.well_formed(), Err(Error::DocumentMalformed { node: paragraph }));

            document.node_mut(paragraph).child_last = second;
            document.node_mut(NODE_ROOT).sibling_next = paragraph;

            assert_eq!(document.well_formed(), Err(Error::DocumentMalformed { node: NODE_ROOT }));

            document.node_mut(NODE_ROOT).sibling_next = NODE_NONE;

            assert_eq!(document.well_formed(), Ok(()));
        });
    }

    #[test]
    fn spans_outside_the_text_are_malformed() {
        with_document(|document| {
            let paragraph = document.node_append(NODE_ROOT, NodeKind::Paragraph).unwrap();
            let text = document.text_append(b"kept").unwrap();
            let kind = NodeKind::Text { href: Span::EMPTY, marks: Marks::NONE, text };
            let node = document.node_append(paragraph, kind).unwrap();
            let past = Span { length: text.length + 1, offset: text.offset };
            let overflowing = Span { length: u32::MAX, offset: text.offset };

            assert_eq!(document.well_formed(), Ok(()));

            document.node_mut(node).kind = NodeKind::Text { href: past, marks: Marks::NONE, text };

            assert_eq!(document.well_formed(), Err(Error::DocumentMalformed { node }));

            document.node_mut(node).kind =
                NodeKind::Image { alternative: text, href: text, url: overflowing };

            assert_eq!(document.well_formed(), Err(Error::DocumentMalformed { node }));
        });
    }
}
