use super::media::{
    BORDER_SIZE_MAX,
    Border,
    BorderColor,
    MEDIA_KINDS,
    MEDIA_LAYOUTS,
    MEDIA_WIDTH_TYPES,
    MediaAttributes,
    MediaShape,
    PercentEncoder,
    attributes_write,
    choice,
    reference_scheme,
    slice_push,
};
use crate::bytes::{
    DECIMAL_DIGIT_COUNT_MAX,
    decimal_format_u32,
    range_from_u32,
    u32_from_usize,
    utf8_validate,
};
use crate::document::{
    Alignment,
    DEPTH_MAX,
    Document,
    HEADING_LEVEL_MAX,
    Marks,
    NODE_COUNT_MAX,
    NODE_NONE,
    NODE_ROOT,
    NodeKind,
    Span,
    TABLE_COLSPAN_MAX,
    TaskState,
    TextRun,
};
use crate::error::{Error, Result};
use crate::json::{ArrayItems, Object, number_u32, object_expect, string_decode, validate};
use crate::xml::BytePush;
use core::mem;
use core::ops::Range;

pub const INPUT_BYTES_MAX: u32 = 64 << 20;
const DATE_BYTES: u32 = 10;
const FRAME_COUNT_MAX: u32 = DEPTH_MAX as u32 * 2 + 2;
const MILLISECONDS_PER_DAY: u64 = 86_400_000;
const PLACE_STEP_COUNT_MAX: u32 = 8;
const ROW_REMOVED: u32 = u32::MAX;
const SPAN_COLUMN_COUNT: u32 = 64;
const SPAN_TABLE_COUNT_MAX: u32 = (DEPTH_MAX as u32).div_euclid(3) + 1;
const TIMESTAMP_DIGIT_COUNT_MAX: u32 = 20;
const TYPE_BYTES_MAX: u32 = 24;
const YEAR_MAX: u64 = 9999;

const _: () = assert!(SPAN_COLUMN_COUNT == TABLE_COLSPAN_MAX);
const _: () = assert!(SPAN_COLUMN_COUNT <= u64::BITS);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Cell,
    Flow,
    Inline,
    Item,
    Row,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holder {
    Flow,
    Inline,
    List,
    Row,
    Table,
}

impl Holder {
    fn of(kind: NodeKind) -> Self {
        assert!(kind.is_block() || kind == NodeKind::Document);

        match kind {
            NodeKind::BlockQuote
            | NodeKind::Document
            | NodeKind::ListItem { .. }
            | NodeKind::TableCell { .. } => Self::Flow,
            NodeKind::CodeBlock { .. } | NodeKind::Heading { .. } | NodeKind::Paragraph => {
                Self::Inline
            }
            NodeKind::List { .. } => Self::List,
            NodeKind::Table { .. } => Self::Table,
            NodeKind::TableRow { .. } => Self::Row,
            NodeKind::HardBreak
            | NodeKind::HTMLBlock { .. }
            | NodeKind::HTMLInline { .. }
            | NodeKind::Image { .. }
            | NodeKind::Text { .. }
            | NodeKind::ThematicBreak
            | NodeKind::Unused => unreachable!("{kind:?} never holds content"),
        }
    }
}

#[derive(Clone, Debug)]
struct Frame {
    items: ArrayItems,
    media: MediaAttributes,
    media_href: Span,
    node: u32,
    owned: bool,
}

impl Frame {
    const EMPTY: Self = Self {
        items: ArrayItems::EMPTY,
        media: MediaAttributes::SINGLE,
        media_href: Span::EMPTY,
        node: NODE_NONE,
        owned: false,
    };
}

#[derive(Clone, Copy, Debug)]
struct TableSpan {
    column: u32,
    header: u64,
    remaining: [u32; SPAN_COLUMN_COUNT as usize],
    row: u32,
    table: u32,
}

impl TableSpan {
    const EMPTY: Self = Self {
        column: 0,
        header: 0,
        remaining: [0; SPAN_COLUMN_COUNT as usize],
        row: NODE_NONE,
        table: NODE_NONE,
    };
}

#[derive(Clone, Copy, Debug)]
struct CellSpan {
    colspan: u32,
    header: bool,
    rowspan: u32,
}

#[derive(Clone, Copy, Debug)]
struct TypeName {
    bytes: [u8; TYPE_BYTES_MAX as usize],
    length: usize,
}

impl TypeName {
    fn as_bytes(&self) -> &[u8] {
        if self.length > TYPE_BYTES_MAX as usize {
            return &[];
        }

        &self.bytes[..self.length]
    }
}

impl BytePush for TypeName {
    fn byte_push(&mut self, byte: u8) -> Result<()> {
        if self.length < TYPE_BYTES_MAX as usize {
            self.bytes[self.length] = byte;
        }

        self.length = self.length.saturating_add(1);

        Ok(())
    }
}

#[derive(Debug)]
struct Reader<'a> {
    frame_count: u32,
    frames: [Frame; FRAME_COUNT_MAX as usize],
    paragraph_implicit: u32,
    source: &'a [u8],
    span_count: u32,
    spans: [TableSpan; SPAN_TABLE_COUNT_MAX as usize],
}

pub fn read(source: &[u8], document: &mut Document) -> Result<()> {
    if source.len() > INPUT_BYTES_MAX as usize {
        return Err(Error::InputCapacity { capacity_bytes: INPUT_BYTES_MAX });
    }

    utf8_validate(source)?;

    let root_start = validate(source)?;
    let root = root_start..u32_from_usize(source.len());

    document.reset();

    assert!(document.node_count() == 1);

    let mut reader = Reader {
        frame_count: 0,
        frames: [Frame::EMPTY; FRAME_COUNT_MAX as usize],
        paragraph_implicit: NODE_NONE,
        source,
        span_count: 0,
        spans: [TableSpan::EMPTY; SPAN_TABLE_COUNT_MAX as usize],
    };

    object_expect(source, &root)?;

    let kind = reader.type_name(&root);

    if kind.is_none_or(|name| name.as_bytes() != b"doc") {
        return Err(Error::ADFMalformed { offset: root_start });
    }

    if let Some(content) = reader.array_field(&root, b"content") {
        reader.frame_push(content, NODE_ROOT, false)?;
    }

    reader.run(document)?;
    tables_finish(document);

    assert!(reader.span_count == 0);
    assert!(document.invariant_violation().is_none());
    debug_assert!(document.links_distinct());

    Ok(())
}

impl Reader<'_> {
    fn run(&mut self, document: &mut Document) -> Result<()> {
        assert!(self.frame_count <= 1);

        for _ in 0..=self.source.len() {
            if self.frame_count == 0 {
                return Ok(());
            }

            let top = (self.frame_count - 1) as usize;

            let Some(item) = self.frames[top].items.next(self.source) else {
                self.frame_pop(document);

                continue;
            };

            let node = self.frames[top].node;

            self.item(item, node, document)?;
        }

        assert!(self.frame_count == 0);

        Ok(())
    }

    fn frame_push(&mut self, content: Range<u32>, node: u32, owned: bool) -> Result<()> {
        assert!(content.end as usize <= self.source.len());
        assert!(node < NODE_COUNT_MAX);
        assert!(self.frame_count <= FRAME_COUNT_MAX);

        if self.frame_count >= FRAME_COUNT_MAX {
            return Err(Error::DepthExceeded { depth_max: DEPTH_MAX });
        }

        let items = ArrayItems::new(self.source, &content);
        self.frames[self.frame_count as usize] = Frame { items, node, owned, ..Frame::EMPTY };
        self.frame_count += 1;

        Ok(())
    }

    fn frame_pop(&mut self, document: &mut Document) {
        assert!(self.frame_count > 0);
        assert!(document.node_count() >= 1);

        let top = (self.frame_count - 1) as usize;
        let Frame { node, owned, .. } = self.frames[top];
        self.frames[top] = Frame::EMPTY;
        self.frame_count -= 1;

        if !owned {
            return;
        }

        if matches!(document.node(node).kind, NodeKind::Table { .. }) {
            self.span_pop(node);
        }

        if document.node(node).child_first == NODE_NONE {
            let parent = document.node(node).parent;

            assert!(node == document.node_count() - 1);

            if let Some(index) = self.span_index(node, document) {
                if self.spans[index].row == node {
                    self.spans[index].row = ROW_REMOVED;
                }
            }

            document.node_pop_last(parent);
            self.implicit_empty_pop(parent, document);
        }
    }

    fn implicit_empty_pop(&self, node: u32, document: &mut Document) {
        assert!(node < document.node_count());

        let mut ancestor = node;

        for _ in 0..=DEPTH_MAX {
            let holder = matches!(
                document.node(ancestor).kind,
                NodeKind::List { .. } | NodeKind::Table { .. },
            );

            let framed =
                self.frames[..self.frame_count as usize].iter().any(|frame| frame.node == ancestor);

            let empty = document.node(ancestor).child_first == NODE_NONE;
            let last = ancestor == document.node_count() - 1;

            if !holder {
                return;
            }

            if framed {
                return;
            }

            if !empty {
                return;
            }

            if !last {
                return;
            }

            let parent = document.node(ancestor).parent;

            document.node_pop_last(parent);
            ancestor = parent;
        }

        unreachable!("implicit containers above node {node} exceed the depth limit")
    }

    fn malformed(&self, item: &Range<u32>) -> Error {
        assert!(item.start as usize <= self.source.len());

        Error::ADFMalformed { offset: item.start }
    }

    fn field(&self, object: &Range<u32>, key: &[u8]) -> Option<Range<u32>> {
        assert!(object.end as usize <= self.source.len());

        Object { range: object.clone(), source: self.source }.field(key)
    }

    fn field_shaped(&self, object: &Range<u32>, key: &[u8], open: u8) -> Option<Range<u32>> {
        assert!(open == b'{' || open == b'[' || open == b'"');

        let value = self.field(object, key)?;
        let shaped = self.source[value.start as usize] == open;

        shaped.then_some(value)
    }

    fn array_field(&self, object: &Range<u32>, key: &[u8]) -> Option<Range<u32>> {
        assert!(object.end as usize <= self.source.len());

        let array = self.field_shaped(object, key, b'[')?;
        let first = ArrayItems::new(self.source, &array).next(self.source);

        first.map(|_| array)
    }

    fn attribute(&self, item: &Range<u32>, key: &[u8]) -> Option<Range<u32>> {
        assert_ne!(key, []);

        let attributes = self.field_shaped(item, b"attrs", b'{')?;

        self.field(&attributes, key)
    }

    fn attribute_text(
        &self,
        item: &Range<u32>,
        key: &[u8],
        document: &mut Document,
    ) -> Result<Span> {
        assert_ne!(key, []);

        let Some(range) = self.attribute(item, key) else {
            return Ok(Span::EMPTY);
        };

        self.string_text(range, document)
    }

    fn string_text(&self, range: Range<u32>, document: &mut Document) -> Result<Span> {
        assert!(range.end as usize <= self.source.len());

        if self.source[range.start as usize] != b'"' {
            return Ok(Span::EMPTY);
        }

        let mut span = Span { length: 0, offset: document.text_length() };

        string_decode_into(self.source, range, document, &mut span)?;

        Ok(span)
    }

    fn type_name(&self, object: &Range<u32>) -> Option<TypeName> {
        assert!(object.end as usize <= self.source.len());

        let range = self.field_shaped(object, b"type", b'"')?;

        Some(self.name_decode(range))
    }

    fn name_decode(&self, string: Range<u32>) -> TypeName {
        assert!(self.is_string(&string));

        let mut name = TypeName { bytes: [0; TYPE_BYTES_MAX as usize], length: 0 };

        let Ok(()) = string_decode(self.source, string, &mut name) else {
            unreachable!("a validated JSON string always decodes into a type name");
        };

        name
    }

    fn item(&mut self, item: Range<u32>, parent: u32, document: &mut Document) -> Result<()> {
        assert!(item.end as usize <= self.source.len());
        assert!(parent < document.node_count());

        object_expect(self.source, &item)?;

        let name = self.type_name(&item).ok_or_else(|| self.malformed(&item))?;
        let content = self.array_field(&item, b"content");

        match name.as_bytes() {
            b"paragraph" | b"caption" => self.paragraph(content, parent, document),
            b"heading" => {
                let level_raw = self.attribute_number(&item, b"level").unwrap_or(1);
                let level_clamped = level_raw.clamp(1, u32::from(HEADING_LEVEL_MAX));
                let level = u8::try_from(level_clamped).unwrap_or(HEADING_LEVEL_MAX);
                let kind = NodeKind::Heading { level };

                self.container(content, parent, Role::Flow, kind, document)
            }
            b"blockquote" | b"panel" | b"expand" | b"nestedExpand" => {
                self.quote(&item, content, parent, document)
            }
            b"bulletList" | b"taskList" | b"decisionList" => {
                let kind = NodeKind::List { ordered: false, start: 1, tight: true };

                self.owned(content, parent, Role::Flow, kind, document)
            }
            b"orderedList" => {
                let start = self.attribute_number(&item, b"order").unwrap_or(1);
                let kind = NodeKind::List { ordered: true, start, tight: true };

                self.owned(content, parent, Role::Flow, kind, document)
            }
            b"listItem" | b"decisionItem" => {
                let kind = NodeKind::ListItem { task: TaskState::None };

                self.container(content, parent, Role::Item, kind, document)
            }
            b"taskItem" | b"blockTaskItem" => {
                let done = self.attribute_choice(&item, b"state", &[b"DONE"]).is_some();
                let task = if done { TaskState::Checked } else { TaskState::Unchecked };
                let kind = NodeKind::ListItem { task };

                self.container(content, parent, Role::Item, kind, document)
            }
            b"codeBlock" => {
                let language = self.attribute_text(&item, b"language", document)?;
                let kind = NodeKind::CodeBlock { language };

                self.container(content, parent, Role::Flow, kind, document)
            }
            b"rule" => self.rule(parent, document),
            b"table" => {
                let kind = NodeKind::Table { column_count: 0 };

                self.owned(content, parent, Role::Flow, kind, document)
            }
            b"tableRow" => {
                let kind = NodeKind::TableRow { header: false };

                self.owned(content, parent, Role::Row, kind, document)
            }
            b"tableHeader" | b"tableCell" => {
                self.cell(&item, content, parent, name.as_bytes() == b"tableHeader", document)
            }
            _ => self.item_inline(&item, &name, content, parent, document),
        }
    }

    fn item_inline(
        &mut self,
        item: &Range<u32>,
        name: &TypeName,
        content: Option<Range<u32>>,
        parent: u32,
        document: &mut Document,
    ) -> Result<()> {
        assert!(item.end as usize <= self.source.len());
        assert!(content.as_ref().is_none_or(|range| range.end as usize <= self.source.len()));
        assert!(parent < document.node_count());

        match name.as_bytes() {
            b"text" => self.text(item, parent, document),
            b"hardBreak" => self.inline_node(parent, NodeKind::HardBreak, document),
            b"mention" => self.mention(item, parent, document),
            b"emoji" => self.attribute_inline(item, parent, b"shortName", document),
            b"status" | b"placeholder" | b"extension" | b"inlineExtension" => {
                self.attribute_inline(item, parent, b"text", document)
            }
            b"date" => self.date(item, parent, document),
            b"inlineCard" => self.card(item, parent, false, document),
            b"blockCard" | b"embedCard" => self.card(item, parent, true, document),
            b"media" => self.media(item, parent, true, document),
            b"mediaInline" => self.media(item, parent, false, document),
            b"mediaGroup" => self.media_container(item, content, parent, true, document),
            b"mediaSingle" => self.media_container(item, content, parent, false, document),
            b"syncBlock" => Ok(()),
            _ => self.transparent(content, parent),
        }
    }

    fn place(&mut self, parent: u32, role: Role, document: &mut Document) -> Result<u32> {
        assert!(parent < document.node_count());
        assert!(placeable(parent, role, document));

        let mut container = parent;

        for _ in 0..PLACE_STEP_COUNT_MAX {
            let holder = Holder::of(document.node(container).kind);

            container = match (holder, role) {
                (Holder::Inline, Role::Inline)
                | (Holder::Flow, Role::Flow)
                | (Holder::List, Role::Item)
                | (Holder::Table, Role::Row)
                | (Holder::Row, Role::Cell) => return Ok(container),
                (Holder::Inline, _) | (Holder::Row, Role::Row) => {
                    unreachable!("{role:?} cannot be placed under node {container}")
                }
                (Holder::Flow, Role::Inline) => {
                    let last = document.node(container).child_last;
                    let reusable = last != NODE_NONE && last == self.paragraph_implicit;

                    if reusable {
                        return Ok(last);
                    }

                    let paragraph = document.node_append(container, NodeKind::Paragraph)?;
                    self.paragraph_implicit = paragraph;

                    return Ok(paragraph);
                }
                (Holder::Flow, Role::Item) => {
                    let kind = NodeKind::List { ordered: false, start: 1, tight: true };

                    reuse_or_append(container, kind, document)?
                }
                (Holder::Flow, Role::Row | Role::Cell) => {
                    reuse_or_append(container, NodeKind::Table { column_count: 0 }, document)?
                }
                (Holder::List, _) => {
                    let kind = NodeKind::ListItem { task: TaskState::None };

                    reuse_or_append(container, kind, document)?
                }
                (Holder::Table, _) => {
                    reuse_or_append(container, NodeKind::TableRow { header: false }, document)?
                }
                (Holder::Row, _) => {
                    let kind = NodeKind::TableCell {
                        alignment: Alignment::None,
                        colspan: 1,
                        header: false,
                    };

                    reuse_or_append(container, kind, document)?
                }
            };
        }

        unreachable!("placement of {role:?} under node {parent} did not settle")
    }

    fn inline_container(&mut self, parent: u32, document: &mut Document) -> Result<u32> {
        assert!(parent < document.node_count());

        let container = self.place(parent, Role::Inline, document)?;

        assert!(Holder::of(document.node(container).kind) == Holder::Inline);

        Ok(container)
    }

    fn paragraph(
        &mut self,
        content: Option<Range<u32>>,
        parent: u32,
        document: &mut Document,
    ) -> Result<()> {
        assert!(content.as_ref().is_none_or(|range| range.end as usize <= self.source.len()));
        assert!(parent < document.node_count());

        let empty = content.is_none();
        let result = self.container(content, parent, Role::Flow, NodeKind::Paragraph, document);

        if empty {
            if matches!(result, Err(Error::DepthExceeded { .. })) {
                return Ok(());
            }
        }

        result
    }

    fn paragraph_fresh(&mut self, parent: u32, document: &mut Document) -> Result<u32> {
        assert!(parent < document.node_count());

        if !placeable(parent, Role::Flow, document) {
            return Ok(parent);
        }

        let container = self.place(parent, Role::Flow, document)?;

        document.node_append(container, NodeKind::Paragraph)
    }

    fn transparent(&mut self, content: Option<Range<u32>>, parent: u32) -> Result<()> {
        assert!(content.as_ref().is_none_or(|range| range.end as usize <= self.source.len()));
        assert!(parent < NODE_COUNT_MAX);
        assert!(self.frame_count <= FRAME_COUNT_MAX);

        content.map_or(Ok(()), |content| self.frame_push(content, parent, false))
    }

    fn container(
        &mut self,
        content: Option<Range<u32>>,
        parent: u32,
        role: Role,
        kind: NodeKind,
        document: &mut Document,
    ) -> Result<()> {
        assert!(content.as_ref().is_none_or(|range| range.end as usize <= self.source.len()));
        assert!(parent < document.node_count());
        assert!(kind.is_block());

        if !placeable(parent, role, document) {
            return self.transparent(content, parent);
        }

        let container = self.place(parent, role, document)?;
        let node = document.node_append(container, kind)?;

        content.map_or(Ok(()), |content| self.frame_push(content, node, false))
    }

    fn owned(
        &mut self,
        content: Option<Range<u32>>,
        parent: u32,
        role: Role,
        kind: NodeKind,
        document: &mut Document,
    ) -> Result<()> {
        assert!(content.as_ref().is_none_or(|range| range.end as usize <= self.source.len()));
        assert!(parent < document.node_count());
        assert!(matches!(
            kind,
            NodeKind::List { .. } | NodeKind::Table { .. } | NodeKind::TableRow { .. },
        ));

        let Some(content) = content else {
            return Ok(());
        };

        if !placeable(parent, role, document) {
            return self.transparent(Some(content), parent);
        }

        let container = self.place(parent, role, document)?;
        let node = document.node_append(container, kind)?;

        if matches!(kind, NodeKind::Table { .. }) {
            self.span_push(node)?;
        }

        if matches!(kind, NodeKind::TableRow { .. }) {
            self.span_row_enter(node, document);
        }

        self.frame_push(content, node, true)
    }

    fn quote(
        &mut self,
        item: &Range<u32>,
        content: Option<Range<u32>>,
        parent: u32,
        document: &mut Document,
    ) -> Result<()> {
        assert!(item.end as usize <= self.source.len());
        assert!(content.as_ref().is_none_or(|range| range.end as usize <= self.source.len()));
        assert!(parent < document.node_count());

        let title = self.attribute_text(item, b"title", document)?;
        let heading = TextRun { href: Span::EMPTY, marks: Marks::STRONG, text: title };

        if !placeable(parent, Role::Flow, document) {
            self.text_run_place(parent, heading, document)?;

            return self.transparent(content, parent);
        }

        let container = self.place(parent, Role::Flow, document)?;
        let node = document.node_append(container, NodeKind::BlockQuote)?;

        if !title.is_empty() {
            let paragraph = document.node_append(node, NodeKind::Paragraph)?;

            document.text_node_place(paragraph, heading)?;
        }

        content.map_or(Ok(()), |content| self.frame_push(content, node, false))
    }

    fn rule(&mut self, parent: u32, document: &mut Document) -> Result<()> {
        assert!(parent < document.node_count());

        if !placeable(parent, Role::Flow, document) {
            return Ok(());
        }

        let container = self.place(parent, Role::Flow, document)?;

        document.node_append(container, NodeKind::ThematicBreak)?;

        Ok(())
    }

    fn cell(
        &mut self,
        item: &Range<u32>,
        content: Option<Range<u32>>,
        parent: u32,
        header: bool,
        document: &mut Document,
    ) -> Result<()> {
        assert!(item.end as usize <= self.source.len());
        assert!(content.as_ref().is_none_or(|range| range.end as usize <= self.source.len()));
        assert!(parent < document.node_count());

        let colspan =
            self.attribute_number(item, b"colspan").unwrap_or(1).clamp(1, TABLE_COLSPAN_MAX);

        let rowspan = self.attribute_number(item, b"rowspan").unwrap_or(1).max(1);

        if !placeable(parent, Role::Cell, document) {
            return self.transparent(content, parent);
        }

        let row = self.place(parent, Role::Cell, document)?;

        self.span_placeholders(row, document)?;

        let kind = NodeKind::TableCell { alignment: Alignment::None, colspan, header };
        let cell = document.node_append(row, kind)?;

        self.span_record(row, CellSpan { colspan, header, rowspan }, document);

        content.map_or(Ok(()), |content| self.frame_push(content, cell, false))
    }

    fn text(&mut self, item: &Range<u32>, parent: u32, document: &mut Document) -> Result<()> {
        assert!(item.end as usize <= self.source.len());
        assert!(parent < document.node_count());

        let (marks, href) = self.marks(item, document)?;
        let text_range = self.field(item, b"text").ok_or_else(|| self.malformed(item))?;
        let mut text = Span { length: 0, offset: document.text_length() };

        string_decode_into(self.source, text_range, document, &mut text)?;

        self.text_run_place(parent, TextRun { href, marks, text }, document)
    }

    fn marks(&self, item: &Range<u32>, document: &mut Document) -> Result<(Marks, Span)> {
        assert!(item.end as usize <= self.source.len());

        let mut marks = Marks::NONE;
        let mut href = Span::EMPTY;

        let Some(array) = self.field_shaped(item, b"marks", b'[') else {
            return Ok((marks, href));
        };

        let mark_count_max = array.len();
        let mut items = ArrayItems::new(self.source, &array);

        for _ in 0..mark_count_max {
            let Some(mark) = items.next(self.source) else {
                break;
            };

            if self.source[mark.start as usize] != b'{' {
                continue;
            }

            let Some(name) = self.type_name(&mark) else {
                continue;
            };

            match name.as_bytes() {
                b"strong" => marks = marks.union(Marks::STRONG),
                b"em" => marks = marks.union(Marks::EMPHASIS),
                b"strike" => marks = marks.union(Marks::STRIKETHROUGH),
                b"code" => marks = marks.union(Marks::CODE),
                b"link" => href = self.attribute_text(&mark, b"href", document)?,
                _ => {}
            }
        }

        assert!(href.end() <= document.text_length());

        Ok((marks, href))
    }

    fn text_run_place(&mut self, parent: u32, run: TextRun, document: &mut Document) -> Result<()> {
        assert!(parent < document.node_count());
        assert!(run.text.end() <= document.text_length());

        if run.text.is_empty() {
            return Ok(());
        }

        let container = self.inline_container(parent, document)?;
        let code = matches!(document.node(container).kind, NodeKind::CodeBlock { .. });

        let placed = if code {
            TextRun { href: Span::EMPTY, marks: Marks::NONE, text: run.text }
        } else {
            run
        };

        document.text_node_place(container, placed)
    }

    fn inline_node(&mut self, parent: u32, kind: NodeKind, document: &mut Document) -> Result<()> {
        assert!(parent < document.node_count());
        assert!(kind.is_inline());

        let container = self.inline_container(parent, document)?;

        if !matches!(document.node(container).kind, NodeKind::CodeBlock { .. }) {
            document.node_append(container, kind)?;

            return Ok(());
        }

        let text = if let NodeKind::Image { alternative, .. } = kind {
            alternative
        } else {
            document.text_append(b"\n")?
        };

        self.text_run_place(
            container,
            TextRun { href: Span::EMPTY, marks: Marks::NONE, text },
            document,
        )
    }

    fn attribute_inline(
        &mut self,
        item: &Range<u32>,
        parent: u32,
        fallback: &[u8],
        document: &mut Document,
    ) -> Result<()> {
        assert!(item.end as usize <= self.source.len());
        assert!(parent < document.node_count());

        let mut text = self.attribute_text(item, b"text", document)?;

        if text.is_empty() {
            text = self.attribute_text(item, fallback, document)?;
        }

        self.text_run_place(
            parent,
            TextRun { href: Span::EMPTY, marks: Marks::NONE, text },
            document,
        )
    }

    fn mention(&mut self, item: &Range<u32>, parent: u32, document: &mut Document) -> Result<()> {
        assert!(item.end as usize <= self.source.len());
        assert!(parent < document.node_count());

        let mut text = self.attribute_text(item, b"text", document)?;

        if text.is_empty() {
            if let Some(identifier) = self.attribute(item, b"id") {
                if self.source[identifier.start as usize] == b'"' {
                    text = document.text_append(b"@")?;

                    string_decode_into(self.source, identifier, document, &mut text)?;
                }
            }
        }

        self.text_run_place(
            parent,
            TextRun { href: Span::EMPTY, marks: Marks::NONE, text },
            document,
        )
    }

    fn date(&mut self, item: &Range<u32>, parent: u32, document: &mut Document) -> Result<()> {
        assert!(item.end as usize <= self.source.len());
        assert!(parent < document.node_count());

        let Some(timestamp) = self.attribute(item, b"timestamp") else {
            return Ok(());
        };

        let raw = &self.source[range_from_u32(&timestamp)];
        let quoted = raw.len() >= 2 && raw[0] == b'"';
        let digits = if quoted { &raw[1..raw.len() - 1] } else { raw };

        if digits.is_empty() {
            return Ok(());
        }

        if digits.len() > TIMESTAMP_DIGIT_COUNT_MAX as usize {
            return Ok(());
        }

        let mut milliseconds: u64 = 0;

        for &digit in digits {
            if !digit.is_ascii_digit() {
                return Ok(());
            }

            milliseconds = milliseconds.saturating_mul(10).saturating_add(u64::from(digit - b'0'));
        }

        let mut formatted = [0u8; DATE_BYTES as usize];

        date_format(milliseconds / MILLISECONDS_PER_DAY, &mut formatted);

        let text = document.text_append(&formatted)?;

        self.text_run_place(
            parent,
            TextRun { href: Span::EMPTY, marks: Marks::NONE, text },
            document,
        )
    }

    fn card(
        &mut self,
        item: &Range<u32>,
        parent: u32,
        block: bool,
        document: &mut Document,
    ) -> Result<()> {
        assert!(item.end as usize <= self.source.len());
        assert!(parent < document.node_count());

        let mut url = self.attribute_text(item, b"url", document)?;

        if url.is_empty() {
            if let Some(data) = self.attribute(item, b"data") {
                if self.source[data.start as usize] == b'{' {
                    if let Some(range) = self.field(&data, b"url") {
                        url = self.string_text(range, document)?;
                    }
                }
            }
        }

        if url.is_empty() {
            return Ok(());
        }

        let container = if block { self.paragraph_fresh(parent, document)? } else { parent };

        self.text_run_place(
            container,
            TextRun { href: url, marks: Marks::NONE, text: url },
            document,
        )
    }

    fn attribute_choice(
        &self,
        item: &Range<u32>,
        key: &[u8],
        choices: &[&'static [u8]],
    ) -> Option<&'static [u8]> {
        assert_ne!(key, []);
        assert_ne!(choices.len(), 0);

        let range = self.attribute(item, key).filter(|range| self.is_string(range))?;

        choice(self.name_decode(range).as_bytes(), choices)
    }

    fn attribute_number(&self, item: &Range<u32>, key: &[u8]) -> Option<u32> {
        assert_ne!(key, []);

        let value = self.attribute(item, key)?;

        number_u32(self.source, value)
    }

    fn media_container(
        &mut self,
        item: &Range<u32>,
        content: Option<Range<u32>>,
        parent: u32,
        group: bool,
        document: &mut Document,
    ) -> Result<()> {
        assert!(content.as_ref().is_none_or(|range| range.end as usize <= self.source.len()));
        assert!(parent < NODE_COUNT_MAX);

        let media = if group {
            MediaAttributes { shape: MediaShape::Group, ..MediaAttributes::SINGLE }
        } else {
            self.media_single_attributes(item)
        };

        assert!(media.single_width_valid());

        let Some(content) = content else {
            return Ok(());
        };

        let (_, media_href) = self.marks(item, document)?;

        self.frame_push(content, parent, false)?;

        let top = self.frame_count as usize - 1;

        self.frames[top].media = media;
        self.frames[top].media_href = media_href;

        Ok(())
    }

    fn media_border(&self, item: &Range<u32>) -> Option<Border> {
        assert!(item.end as usize <= self.source.len());

        let array = self.field_shaped(item, b"marks", b'[')?;
        let mark_count_max = array.len();
        let mut items = ArrayItems::new(self.source, &array);
        let mut border = None;

        for _ in 0..mark_count_max {
            let Some(mark) = items.next(self.source) else {
                break;
            };

            if self.source[mark.start as usize] != b'{' {
                continue;
            }

            if self.type_name(&mark).is_some_and(|name| name.as_bytes() == b"border") {
                border = self.border(&mark);
            }
        }

        border
    }

    fn border(&self, mark: &Range<u32>) -> Option<Border> {
        assert!(mark.end as usize <= self.source.len());

        let size = self.attribute_number(mark, b"size")?;
        let color_range = self.attribute(mark, b"color").filter(|range| self.is_string(range))?;
        let quoted = &self.source[color_range.start as usize..color_range.end as usize];
        let hex = quoted.strip_prefix(b"\"#").and_then(|rest| rest.strip_suffix(b"\""));

        assert!(quoted.first() == Some(&b'"'));

        hex.and_then(BorderColor::parse)
            .filter(|_| (1..=BORDER_SIZE_MAX).contains(&size))
            .map(|color| Border { color, size })
    }

    fn media_single_attributes(&self, item: &Range<u32>) -> MediaAttributes {
        assert!(item.end as usize <= self.source.len());

        let mut media = MediaAttributes {
            layout: self.attribute_choice(item, b"layout", &MEDIA_LAYOUTS),
            single_width: self.attribute_number(item, b"width"),
            single_width_type: self.attribute_choice(item, b"widthType", &MEDIA_WIDTH_TYPES),
            ..MediaAttributes::SINGLE
        };

        if !media.single_width_valid() {
            media.single_width = None;
            media.single_width_type = None;
        }

        assert!(media.single_width_valid());

        media
    }

    fn media_reference(
        &self,
        item: &Range<u32>,
        container: MediaAttributes,
        document: &mut Document,
    ) -> Result<Span> {
        assert!(container.single_width_valid());

        let id = self.attribute(item, b"id").filter(|range| self.is_string(range));
        let collection = self.attribute(item, b"collection").filter(|range| self.is_string(range));

        let Some(id) = id else {
            return Ok(Span::EMPTY);
        };

        let attributes = MediaAttributes {
            height: self.attribute_number(item, b"height"),
            kind: self.attribute_choice(item, b"type", &MEDIA_KINDS),
            width: self.attribute_number(item, b"width"),
            ..container
        };

        let start = document.text_length();

        slice_push(reference_scheme(), document)?;

        if let Some(collection) = collection {
            let collection_start = document.text_length();

            string_decode(self.source, collection, &mut PercentEncoder { target: document })?;

            if document.text_length() > collection_start {
                document.byte_push(b'/')?;
            }
        }

        let id_start = document.text_length();

        string_decode(self.source, id, &mut PercentEncoder { target: document })?;

        if document.text_length() == id_start {
            return Ok(Span::EMPTY);
        }

        attributes_write(&attributes, document)?;

        let reference = Span { length: document.text_length() - start, offset: start };

        assert!(reference.length > u32_from_usize(reference_scheme().len()));

        Ok(reference)
    }

    fn is_string(&self, range: &Range<u32>) -> bool {
        assert!(range.end as usize <= self.source.len());

        range.start < range.end && self.source[range.start as usize] == b'"'
    }

    fn media(
        &mut self,
        item: &Range<u32>,
        parent: u32,
        block: bool,
        document: &mut Document,
    ) -> Result<()> {
        assert!(item.end as usize <= self.source.len());
        assert!(parent < document.node_count());

        let alternative = self.attribute_text(item, b"alt", document)?;
        let mut url = self.attribute_text(item, b"url", document)?;
        let (_, mut href) = self.marks(item, document)?;
        let frame = &self.frames[self.frame_count as usize - 1];

        if href == Span::EMPTY {
            if block {
                href = frame.media_href;
            }
        }

        if url.is_empty() {
            let border = self.media_border(item);

            let shape = if block {
                frame.media
            } else {
                MediaAttributes { shape: MediaShape::Inline, ..MediaAttributes::SINGLE }
            };
            let container = MediaAttributes { border, ..shape };

            url = self.media_reference(item, container, document)?;
        }

        let container = if block { self.paragraph_fresh(parent, document)? } else { parent };

        self.inline_node(container, NodeKind::Image { alternative, href, url }, document)
    }

    fn span_index(&self, row: u32, document: &Document) -> Option<usize> {
        assert!(row < document.node_count());
        assert!(self.span_count <= SPAN_TABLE_COUNT_MAX);

        if self.span_count == 0 {
            return None;
        }

        let index = (self.span_count - 1) as usize;
        let table = document.node(row).parent;

        (self.spans[index].table == table).then_some(index)
    }

    fn span_push(&mut self, table: u32) -> Result<()> {
        assert!(table != NODE_NONE);

        if self.span_count == SPAN_TABLE_COUNT_MAX {
            return Err(Error::DepthExceeded { depth_max: DEPTH_MAX });
        }

        self.spans[self.span_count as usize] = TableSpan { table, ..TableSpan::EMPTY };
        self.span_count += 1;

        Ok(())
    }

    fn span_pop(&mut self, table: u32) {
        assert!(self.span_count > 0);
        assert!(self.spans[(self.span_count - 1) as usize].table == table);

        self.span_count -= 1;
        self.spans[self.span_count as usize] = TableSpan::EMPTY;
    }

    fn span_row_enter(&mut self, row: u32, document: &Document) {
        assert!(row < document.node_count());

        let Some(index) = self.span_index(row, document) else {
            return;
        };

        let span = &mut self.spans[index];

        if span.row == row {
            return;
        }

        if span.row != NODE_NONE {
            for column in span.column.min(SPAN_COLUMN_COUNT)..SPAN_COLUMN_COUNT {
                span.remaining[column as usize] = span.remaining[column as usize].saturating_sub(1);
            }
        }

        span.row = row;
        span.column = 0;
    }

    fn span_placeholders(&mut self, row: u32, document: &mut Document) -> Result<()> {
        assert!(row < document.node_count());

        self.span_row_enter(row, document);

        let Some(index) = self.span_index(row, document) else {
            return Ok(());
        };

        for _ in 0..SPAN_COLUMN_COUNT {
            let span = &mut self.spans[index];
            let column = span.column;

            if column >= SPAN_COLUMN_COUNT {
                break;
            }

            if span.remaining[column as usize] == 0 {
                break;
            }

            span.remaining[column as usize] -= 1;
            span.column += 1;

            let header = (span.header >> column) & 1 == 1;
            let kind = NodeKind::TableCell { alignment: Alignment::None, colspan: 1, header };

            document.node_append(row, kind)?;
        }

        Ok(())
    }

    fn span_record(&mut self, row: u32, cell: CellSpan, document: &Document) {
        assert!(row < document.node_count());
        assert!(cell.colspan >= 1);
        assert!(cell.rowspan >= 1);

        let Some(index) = self.span_index(row, document) else {
            return;
        };

        let span = &mut self.spans[index];
        let end = span.column.saturating_add(cell.colspan).min(SPAN_COLUMN_COUNT);

        for column in span.column.min(SPAN_COLUMN_COUNT)..end {
            span.remaining[column as usize] = cell.rowspan - 1;

            if cell.header {
                span.header |= 1 << column;
            } else {
                span.header &= !(1 << column);
            }
        }

        span.column = span.column.saturating_add(cell.colspan);
    }
}

fn string_decode_into(
    source: &[u8],
    range: Range<u32>,
    document: &mut Document,
    span: &mut Span,
) -> Result<()> {
    assert!(range.end as usize <= source.len());
    assert!(span.end() == document.text_length());

    string_decode(source, range, document)?;
    span.length = document.text_length() - span.offset;

    assert!(span.end() == document.text_length());

    Ok(())
}

fn placeable(parent: u32, role: Role, document: &Document) -> bool {
    assert!(parent < document.node_count());

    match Holder::of(document.node(parent).kind) {
        Holder::Inline => role == Role::Inline,
        Holder::Row => role != Role::Row,
        Holder::Flow | Holder::List | Holder::Table => true,
    }
}

fn reuse_or_append(container: u32, kind: NodeKind, document: &mut Document) -> Result<u32> {
    assert!(container < document.node_count());
    assert!(kind.is_block());

    let last = document.node(container).child_last;

    let reusable = last != NODE_NONE
        && mem::discriminant(&document.node(last).kind) == mem::discriminant(&kind);

    if reusable {
        return Ok(last);
    }

    document.node_append(container, kind)
}

fn tables_finish(document: &mut Document) {
    assert!(document.node_count() >= 1);

    for index in 1..document.node_count() {
        match document.node(index).kind {
            NodeKind::Table { .. } => document.table_finish(index),
            NodeKind::TableRow { .. } => row_finish(document, index),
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
            | NodeKind::TableCell { .. }
            | NodeKind::Text { .. }
            | NodeKind::ThematicBreak
            | NodeKind::Unused => {}
        }
    }
}

fn row_finish(document: &mut Document, row: u32) {
    assert!(row < document.node_count());

    let mut cells = document.children(row);
    let mut any = false;
    let mut all_header = true;

    for _ in 0..document.node_count() {
        let Some(cell) = cells.next(document) else {
            break;
        };

        if let NodeKind::TableCell { header, .. } = document.node(cell).kind {
            any = true;
            all_header = all_header && header;
        }
    }

    document.node_mut(row).kind = NodeKind::TableRow { header: any && all_header };
}

fn digit_pair_write(value: u64, out: &mut [u8]) {
    assert!(value < 100);
    assert!(out.len() == 2);

    let Ok(narrow) = u8::try_from(value) else { unreachable!("{value} is below 100") };
    out[0] = b'0' + narrow.div_euclid(10);
    out[1] = b'0' + narrow % 10;
}

fn date_format(days: u64, out: &mut [u8; DATE_BYTES as usize]) {
    assert!(days <= u64::MAX.div_euclid(MILLISECONDS_PER_DAY));

    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted % 146_097;

    let year_of_era = (day_of_era - day_of_era.div_euclid(1460) + day_of_era.div_euclid(36_524)
        - day_of_era.div_euclid(146_096))
    .div_euclid(365);

    assert!(year_of_era < 400);

    let day_of_year =
        day_of_era - (365 * year_of_era + year_of_era.div_euclid(4) - year_of_era.div_euclid(100));

    let month_index = (5 * day_of_year + 2).div_euclid(153);
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = (year_of_era + era * 400 + u64::from(month <= 2)).min(YEAR_MAX);

    assert!(month >= 1);
    assert!(month <= 12);

    let Ok(year_narrow) = u32::try_from(year) else { unreachable!("{year} is clamped") };
    let mut digits = [0u8; DECIMAL_DIGIT_COUNT_MAX as usize];
    let year_length = decimal_format_u32(year_narrow, &mut digits);

    out.fill(b'0');
    out[4 - year_length..4].copy_from_slice(&digits[..year_length]);
    out[4] = b'-';

    digit_pair_write(month, &mut out[5..7]);
    out[7] = b'-';

    let day = day_of_year - (153 * month_index + 2).div_euclid(5) + 1;

    digit_pair_write(day, &mut out[8..10]);

    assert!(day >= 1);
    assert!(day <= 31);
}

#[cfg(test)]
mod tests {
    use super::{MILLISECONDS_PER_DAY, date_format};

    #[test]
    fn formats_dates() {
        let mut out = [0u8; 10];

        date_format(0, &mut out);
        assert_eq!(&out, b"1970-01-01");
        date_format(19_723, &mut out);
        assert_eq!(&out, b"2024-01-01");
        date_format(20_454, &mut out);
        assert_eq!(&out, b"2026-01-01");
        date_format(u64::MAX.div_euclid(MILLISECONDS_PER_DAY), &mut out);
        assert!(out.starts_with(b"9999-"));
    }
}
