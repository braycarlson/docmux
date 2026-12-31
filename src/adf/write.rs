use super::media::{
    BORDER_SIZE_MAX,
    Border,
    MEDIA_LAYOUT_DEFAULT,
    MediaReference,
    MediaShape,
    component_string_write,
    reference_parse,
};
use crate::bytes::Sink;
use crate::document::{
    DEPTH_MAX,
    Document,
    HEADING_LEVEL_MAX,
    Marks,
    NODE_NONE,
    NODE_ROOT,
    NodeKind,
    Span,
    TaskState,
    TextRun,
    Walk,
    WalkEvent,
};
use crate::error::Result;
use crate::json::{string_body_write, string_write};

const ARRAY_STACK_MAX: u32 = DEPTH_MAX as u32 * 2 + 4;
const GLYPH_CHECKED: &str = "\u{2611} ";
const GLYPH_UNCHECKED: &str = "\u{2610} ";
const RULE_TEXT: &str = "\u{2500}\u{2500}\u{2500}";
const WRAPPER_COUNT_MAX: u32 = DEPTH_MAX as u32 + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Context {
    Cell,
    Document,
    Item,
    Quote,
}

#[derive(Clone, Copy, Debug)]
struct ImageSpans {
    alternative: Span,
    href: Span,
    url: Span,
}

#[derive(Clone, Copy, Debug)]
struct MediaMarks {
    border: Option<Border>,
    href: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wrapper {
    HeadingAsParagraph,
    MediaSingle,
    None,
    Paragraph,
    ParagraphOnly,
    TaskClosed,
    TaskHolder,
    TaskItem,
    TaskList,
    Transparent,
}

#[derive(Debug)]
struct Writer<'a, 'b, 'c> {
    array_count: u32,
    arrays: [bool; ARRAY_STACK_MAX as usize],
    document: &'c Document,
    glyph_pending: TaskState,
    media_group_open: bool,
    sink: &'b mut Sink<'a>,
    strong_forced: u32,
    task_item_identifier: u32,
    task_list_identifier: u32,
    text_href: Span,
    text_marks: Marks,
    text_open: bool,
    wrappers: [Wrapper; WRAPPER_COUNT_MAX as usize],
}

pub fn write(document: &Document, output: &mut [u8]) -> Result<u32> {
    document.well_formed()?;

    assert!(document.node_count() >= 1);
    assert!(document.node(NODE_ROOT).kind == NodeKind::Document);

    let mut sink = Sink::new(output);

    let mut writer = Writer {
        array_count: 0,
        arrays: [false; ARRAY_STACK_MAX as usize],
        document,
        glyph_pending: TaskState::None,
        media_group_open: false,
        sink: &mut sink,
        strong_forced: 0,
        task_item_identifier: 0,
        task_list_identifier: 0,
        text_href: Span::EMPTY,
        text_marks: Marks::NONE,
        text_open: false,
        wrappers: [Wrapper::None; WRAPPER_COUNT_MAX as usize],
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

    assert!(writer.array_count == 0);
    assert!(writer.strong_forced == 0);
    assert!(writer.glyph_pending == TaskState::None);
    assert!(!writer.text_open);

    Ok(sink.length())
}

impl Writer<'_, '_, '_> {
    fn array_open(&mut self) -> Result<()> {
        assert!(self.array_count < ARRAY_STACK_MAX);

        self.sink.write(b"[")?;
        self.arrays[self.array_count as usize] = false;
        self.array_count += 1;

        assert!(self.array_count <= ARRAY_STACK_MAX);

        Ok(())
    }

    fn array_close(&mut self) -> Result<()> {
        assert!(self.array_count > 0);

        self.text_close()?;

        self.array_end()
    }

    fn array_end(&mut self) -> Result<()> {
        assert!(self.array_count > 0);
        assert!(!self.text_open);

        self.array_count -= 1;

        assert!(self.array_count < ARRAY_STACK_MAX);

        self.sink.write(b"]")
    }

    fn array_is_empty(&self) -> bool {
        assert!(self.array_count > 0);

        !self.arrays[(self.array_count - 1) as usize]
    }

    fn item_separate(&mut self) -> Result<()> {
        assert!(self.array_count > 0);
        assert!(!self.text_open);

        let top = (self.array_count - 1) as usize;

        if self.arrays[top] {
            self.sink.write(b",")?;
        }

        self.arrays[top] = true;

        assert!(self.arrays[top]);

        Ok(())
    }

    fn node_open(&mut self, type_name: &[u8]) -> Result<()> {
        assert_ne!(type_name, []);
        assert!(type_name.is_ascii());

        self.text_close()?;

        self.node_head(type_name)
    }

    fn node_head(&mut self, type_name: &[u8]) -> Result<()> {
        assert_ne!(type_name, []);
        assert!(type_name.is_ascii());

        self.item_separate()?;
        self.sink.write(b"{\"type\":\"")?;
        self.sink.write(type_name)?;

        self.sink.write(b"\"")
    }

    fn content_open(&mut self) -> Result<()> {
        assert!(self.array_count < ARRAY_STACK_MAX);

        self.sink.write(b",\"content\":")?;
        self.array_open()?;

        assert!(self.array_count > 0);

        Ok(())
    }

    fn content_close(&mut self) -> Result<()> {
        assert!(self.array_count > 0);

        self.array_close()?;

        self.sink.write(b"}")
    }

    fn content_close_filled(&mut self) -> Result<()> {
        assert!(self.array_count > 0);

        if self.array_is_empty() {
            self.paragraph_empty()?;
        }

        self.content_close()
    }

    fn paragraph_empty(&mut self) -> Result<()> {
        assert!(self.array_count > 0);

        self.node_open(b"paragraph")?;
        self.content_open()?;
        self.content_close()?;

        assert!(self.arrays[(self.array_count - 1) as usize]);

        Ok(())
    }

    fn paragraph_text(&mut self, text: &[u8]) -> Result<()> {
        assert_ne!(text, []);

        self.node_open(b"paragraph")?;
        self.content_open()?;
        self.text_emit(text, Marks::NONE, Span::EMPTY)?;

        self.content_close()
    }

    fn text_emit(&mut self, bytes: &[u8], marks: Marks, href: Span) -> Result<()> {
        assert!(href.end() <= self.document.text_length());
        assert!(self.array_count > 0);

        if bytes.is_empty() {
            return Ok(());
        }

        let forced = if self.strong_forced > 0 { marks.union(Marks::STRONG) } else { marks };
        let effective = if forced.contains(Marks::CODE) { Marks::CODE } else { forced };

        let continues = self.text_open
            && self.text_marks == effective
            && self.document.span_bytes(self.text_href) == self.document.span_bytes(href);

        if continues {
            return string_body_write(self.sink, bytes);
        }

        self.node_open(b"text")?;
        self.sink.write(b",\"text\":\"")?;
        string_body_write(self.sink, bytes)?;

        self.text_open = true;
        self.text_marks = effective;
        self.text_href = href;

        Ok(())
    }

    fn text_close(&mut self) -> Result<()> {
        if !self.text_open {
            return Ok(());
        }

        self.text_open = false;
        self.sink.write(b"\"")?;

        let marks = self.text_marks;
        let href = self.text_href;

        if marks.is_empty() {
            if href == Span::EMPTY {
                return self.sink.write(b"}");
            }
        }

        self.sink.write(b",\"marks\":")?;
        self.array_open()?;

        let pairs: [(Marks, &[u8]); 4] = [
            (Marks::STRONG, b"strong"),
            (Marks::EMPHASIS, b"em"),
            (Marks::STRIKETHROUGH, b"strike"),
            (Marks::CODE, b"code"),
        ];

        for (mark, name) in pairs {
            if marks.contains(mark) {
                self.node_head(name)?;
                self.sink.write(b"}")?;
            }
        }

        if href != Span::EMPTY {
            self.node_head(b"link")?;
            self.sink.write(b",\"attrs\":{\"href\":")?;
            string_write(self.sink, self.document.span_bytes(href))?;
            self.sink.write(b"}}")?;
        }

        self.array_end()?;

        assert!(!self.text_open);

        self.sink.write(b"}")
    }

    fn context(&self, index: u32) -> Context {
        assert!(index < self.document.node_count());
        assert!(index != NODE_ROOT);

        let mut current = self.document.node(index).parent;

        for _ in 0..=DEPTH_MAX {
            let node = self.document.node(current);
            let wrapper = self.wrappers[usize::from(node.depth)];

            match node.kind {
                NodeKind::Document => return Context::Document,
                NodeKind::BlockQuote if wrapper != Wrapper::Transparent => return Context::Quote,
                NodeKind::ListItem { .. } => return Context::Item,
                NodeKind::TableCell { .. }
                    if matches!(wrapper, Wrapper::None | Wrapper::Paragraph) =>
                {
                    return Context::Cell;
                }
                NodeKind::BlockQuote
                | NodeKind::CodeBlock { .. }
                | NodeKind::HardBreak
                | NodeKind::Heading { .. }
                | NodeKind::HTMLBlock { .. }
                | NodeKind::HTMLInline { .. }
                | NodeKind::Image { .. }
                | NodeKind::List { .. }
                | NodeKind::Paragraph
                | NodeKind::Table { .. }
                | NodeKind::TableCell { .. }
                | NodeKind::TableRow { .. }
                | NodeKind::Text { .. }
                | NodeKind::ThematicBreak
                | NodeKind::Unused => current = node.parent,
            }
        }

        unreachable!("node {index} has no container within {DEPTH_MAX} ancestors")
    }

    fn subtree_contains_table(&self, index: u32) -> bool {
        assert!(index < self.document.node_count());
        assert!(self.document.node(index).kind == NodeKind::BlockQuote);

        let mut walk = Walk::new(self.document, index);

        for _ in 0..self.document.node_count() * 2 {
            let Some(event) = walk.next(self.document) else {
                break;
            };

            if let WalkEvent::Enter(child) = event {
                if matches!(self.document.node(child).kind, NodeKind::Table { .. }) {
                    return true;
                }
            }
        }

        false
    }

    fn item_is_task_shaped(&self, item: u32) -> bool {
        assert!(item < self.document.node_count());

        let document = self.document;

        let NodeKind::ListItem { task } = document.node(item).kind else {
            return false;
        };

        let mut children = document.children(item);
        let mut position: u32 = 0;

        for _ in 0..document.node_count() {
            let Some(child) = children.next(document) else {
                break;
            };

            let kind = document.node(child).kind;
            let lead_paragraph = position == 0 && task != TaskState::None;
            let shaped = matches!(kind, NodeKind::List { .. })
                || (lead_paragraph && kind == NodeKind::Paragraph);

            if !shaped {
                return false;
            }

            position += 1;
        }

        task != TaskState::None || position > 0
    }

    fn list_is_task(&self, index: u32) -> bool {
        assert!(index < self.document.node_count());
        assert!(matches!(self.document.node(index).kind, NodeKind::List { .. }));

        let document = self.document;
        let mut walk = Walk::new(document, index);

        for _ in 0..document.node_count() * 2 {
            let Some(event) = walk.next(document) else {
                return true;
            };

            let WalkEvent::Enter(child) = event else {
                continue;
            };

            match document.node(child).kind {
                NodeKind::List { .. } => {}
                NodeKind::ListItem { .. } => {
                    if !self.item_is_task_shaped(child) {
                        return false;
                    }
                }
                NodeKind::Paragraph => walk.skip_children(document),
                NodeKind::BlockQuote
                | NodeKind::CodeBlock { .. }
                | NodeKind::Document
                | NodeKind::HardBreak
                | NodeKind::Heading { .. }
                | NodeKind::HTMLBlock { .. }
                | NodeKind::HTMLInline { .. }
                | NodeKind::Image { .. }
                | NodeKind::Table { .. }
                | NodeKind::TableCell { .. }
                | NodeKind::TableRow { .. }
                | NodeKind::Text { .. }
                | NodeKind::ThematicBreak
                | NodeKind::Unused => return false,
            }
        }

        true
    }

    fn enter(&mut self, index: u32, walk: &mut Walk) -> Result<()> {
        assert!(index < self.document.node_count());

        let node = *self.document.node(index);
        let depth = usize::from(node.depth);
        let parent_wrapper = if depth == 0 { Wrapper::None } else { self.wrappers[depth - 1] };
        self.wrappers[depth] = Wrapper::None;

        match node.kind {
            NodeKind::Document => {
                self.sink.write(b"{\"version\":1,\"type\":\"doc\"")?;
                self.content_open()?;
            }
            NodeKind::Paragraph => self.paragraph_enter(index, parent_wrapper, depth, walk)?,
            NodeKind::Heading { level } => self.heading_enter(index, level, depth)?,
            NodeKind::BlockQuote => self.block_quote_enter(index, depth)?,
            NodeKind::List { .. } => self.list_enter(index, depth)?,
            NodeKind::ListItem { task } => self.list_item_enter(index, task, depth)?,
            NodeKind::CodeBlock { language } => {
                self.code_block(index, language)?;
                walk.skip_children(self.document);
            }
            NodeKind::ThematicBreak => self.rule(index)?,
            NodeKind::Table { .. } => self.table_enter(index, depth)?,
            NodeKind::TableRow { .. } => {
                if parent_wrapper == Wrapper::Transparent {
                    self.wrappers[depth] = Wrapper::Transparent;
                } else {
                    self.node_open(b"tableRow")?;
                    self.content_open()?;
                }
            }
            NodeKind::TableCell { .. } => {
                if parent_wrapper == Wrapper::Transparent {
                    self.cell_enter_flat(index, depth)?;
                } else {
                    self.cell_enter(index, depth)?;
                }
            }
            NodeKind::Text { href, marks, text } => self.text(TextRun { href, marks, text })?,
            NodeKind::HardBreak => {
                self.node_open(b"hardBreak")?;
                self.sink.write(b"}")?;
            }
            NodeKind::Image { alternative, href, url } => {
                self.image_inline(ImageSpans { alternative, href, url })?;
            }
            NodeKind::HTMLBlock { text } => {
                self.node_open(b"codeBlock")?;
                self.sink.write(b",\"attrs\":{\"language\":\"html\"}")?;
                self.content_open()?;
                self.text_emit(self.document.span_bytes(text), Marks::NONE, Span::EMPTY)?;
                self.content_close()?;
            }
            NodeKind::HTMLInline { text } => {
                self.text_emit(self.document.span_bytes(text), Marks::NONE, Span::EMPTY)?;
            }
            NodeKind::Unused => unreachable!("unused node reached by walk"),
        }

        Ok(())
    }

    fn leave(&mut self, index: u32) -> Result<()> {
        assert!(index < self.document.node_count());

        let node = *self.document.node(index);
        let depth = usize::from(node.depth);
        let wrapper = self.wrappers[depth];

        match node.kind {
            NodeKind::Document | NodeKind::List { .. } => self.content_close()?,
            NodeKind::ListItem { .. } => match wrapper {
                Wrapper::None => self.content_close_filled()?,
                Wrapper::TaskItem => self.content_close()?,
                Wrapper::HeadingAsParagraph
                | Wrapper::MediaSingle
                | Wrapper::Paragraph
                | Wrapper::ParagraphOnly
                | Wrapper::TaskClosed
                | Wrapper::TaskHolder
                | Wrapper::TaskList
                | Wrapper::Transparent => {}
            },
            NodeKind::BlockQuote => {
                if wrapper != Wrapper::Transparent {
                    self.content_close_filled()?;
                }
            }
            NodeKind::Paragraph | NodeKind::Table { .. } | NodeKind::TableRow { .. } => {
                if !matches!(wrapper, Wrapper::Transparent | Wrapper::MediaSingle) {
                    self.content_close()?;
                }
            }
            NodeKind::Heading { .. } => {
                if wrapper == Wrapper::HeadingAsParagraph {
                    self.text_close()?;

                    assert!(self.strong_forced > 0);

                    self.strong_forced -= 1;
                }

                self.content_close()?;
            }
            NodeKind::TableCell { .. } => match wrapper {
                Wrapper::Paragraph => {
                    self.content_close()?;
                    self.content_close()?;
                }
                Wrapper::None => self.content_close_filled()?,
                Wrapper::ParagraphOnly => self.content_close()?,
                Wrapper::HeadingAsParagraph
                | Wrapper::MediaSingle
                | Wrapper::TaskClosed
                | Wrapper::TaskHolder
                | Wrapper::TaskItem
                | Wrapper::TaskList
                | Wrapper::Transparent => {}
            },
            NodeKind::CodeBlock { .. }
            | NodeKind::ThematicBreak
            | NodeKind::Text { .. }
            | NodeKind::HardBreak
            | NodeKind::Image { .. }
            | NodeKind::HTMLBlock { .. }
            | NodeKind::HTMLInline { .. } => {}
            NodeKind::Unused => unreachable!("unused node reached by walk"),
        }

        Ok(())
    }

    fn paragraph_enter(
        &mut self,
        index: u32,
        parent_wrapper: Wrapper,
        depth: usize,
        walk: &mut Walk,
    ) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(depth < WRAPPER_COUNT_MAX as usize);

        if parent_wrapper == Wrapper::TaskItem {
            self.wrappers[depth] = Wrapper::Transparent;

            return Ok(());
        }

        if self.glyph_pending == TaskState::None {
            if self.media_single(index)? {
                self.wrappers[depth] = Wrapper::MediaSingle;
                walk.skip_children(self.document);

                return Ok(());
            }
        }

        self.node_open(b"paragraph")?;
        self.content_open()?;

        let glyph = self.glyph_pending;
        self.glyph_pending = TaskState::None;

        match glyph {
            TaskState::Checked => {
                self.text_emit(GLYPH_CHECKED.as_bytes(), Marks::NONE, Span::EMPTY)
            }
            TaskState::Unchecked => {
                self.text_emit(GLYPH_UNCHECKED.as_bytes(), Marks::NONE, Span::EMPTY)
            }
            TaskState::None => Ok(()),
        }
    }

    fn image_inline(&mut self, image: ImageSpans) -> Result<()> {
        assert!(image.alternative.end() <= self.document.text_length());
        assert!(image.href.end() <= self.document.text_length());
        assert!(image.url.end() <= self.document.text_length());

        let document = self.document;

        let reference = reference_parse(document.span_bytes(image.url)).filter(|reference| {
            reference.attributes.shape == MediaShape::Inline && !reference.attributes.has_layout()
        });

        if let Some(reference) = reference {
            let alternative = document.span_bytes(image.alternative);

            self.node_open(b"mediaInline")?;
            self.media_attributes_write(&reference, alternative)?;

            self.media_marks_write(MediaMarks {
                border: reference.attributes.border,
                href: image.href,
            })?;

            return self.sink.write(b"}");
        }

        let target = if image.href.is_empty() { image.url } else { image.href };
        let candidates = [image.alternative, image.url, target];
        let label = candidates.into_iter().find(|span| !span.is_empty());

        let Some(label) = label else {
            return Ok(());
        };

        self.text_emit(document.span_bytes(label), Marks::NONE, target)
    }

    fn media_marks_write(&mut self, marks: MediaMarks) -> Result<()> {
        assert!(marks.border.is_none_or(|value| value.size <= BORDER_SIZE_MAX));
        assert!(marks.href.end() <= self.document.text_length());

        let MediaMarks { border, href } = marks;

        if border.is_none() {
            if href == Span::EMPTY {
                return Ok(());
            }
        }

        self.sink.write(b",\"marks\":[")?;

        if let Some(border) = border {
            assert!(border.size >= 1);

            self.sink.write(b"{\"type\":\"border\",\"attrs\":{\"size\":")?;
            self.sink.write_u32(border.size)?;
            self.sink.write(b",\"color\":\"#")?;
            border.color.write(self.sink)?;
            self.sink.write(b"\"}}")?;
        }

        if href != Span::EMPTY {
            if border.is_some() {
                self.sink.write(b",")?;
            }

            self.sink.write(b"{\"type\":\"link\",\"attrs\":{\"href\":")?;
            string_write(self.sink, self.document.span_bytes(href))?;
            self.sink.write(b"}}")?;
        }

        self.sink.write(b"]")
    }

    fn media_single(&mut self, index: u32) -> Result<bool> {
        assert!(index < self.document.node_count());

        let Some(image) = self.paragraph_image(index) else {
            return Ok(false);
        };

        let ImageSpans { alternative, href, url } = image;

        let document = self.document;
        let reference = reference_parse(document.span_bytes(url));

        if reference.is_some_and(|reference| reference.attributes.shape == MediaShape::Inline) {
            return Ok(false);
        }

        if let Some(reference) =
            reference.filter(|reference| self.media_group_fits(index, reference))
        {
            return self.media_group_member(index, &reference, image);
        }

        assert!(!self.media_group_open);

        let reference = reference.filter(|reference| {
            reference.attributes.shape == MediaShape::Single
                && reference.attributes.kind != Some(b"image".as_slice())
                && reference.attributes.single_width_valid()
        });

        self.node_open(b"mediaSingle")?;
        self.media_single_attributes_write(reference.as_ref())?;
        self.content_open()?;
        self.node_open(b"media")?;

        if let Some(reference) = reference {
            self.media_attributes_write(&reference, document.span_bytes(alternative))?;
            self.media_marks_write(MediaMarks { border: reference.attributes.border, href })?;
        } else {
            self.sink.write(b",\"attrs\":{\"type\":\"external\",\"url\":")?;
            string_write(self.sink, document.span_bytes(url))?;
            self.alternative_write(document.span_bytes(alternative))?;
            self.sink.write(b"}")?;
            self.media_marks_write(MediaMarks { border: None, href })?;
        }

        self.sink.write(b"}")?;
        self.content_close()?;

        Ok(true)
    }

    fn paragraph_image(&self, index: u32) -> Option<ImageSpans> {
        assert!(index < self.document.node_count());

        let document = self.document;
        let node = document.node(index);
        let child = node.child_first;

        if node.kind != NodeKind::Paragraph {
            return None;
        }

        if child == NODE_NONE {
            return None;
        }

        if document.node(child).sibling_next != NODE_NONE {
            return None;
        }

        let NodeKind::Image { alternative, href, url } = document.node(child).kind else {
            return None;
        };

        (!url.is_empty()).then_some(ImageSpans { alternative, href, url })
    }

    fn media_group_fits(&self, index: u32, reference: &MediaReference<'_>) -> bool {
        assert!(index < self.document.node_count());

        reference.attributes.shape == MediaShape::Group
            && reference.attributes.kind != Some(b"image".as_slice())
            && !reference.attributes.has_layout()
            && self.context(index) != Context::Item
    }

    fn media_group_member(
        &mut self,
        index: u32,
        reference: &MediaReference<'_>,
        image: ImageSpans,
    ) -> Result<bool> {
        assert!(self.media_group_fits(index, reference));
        assert!(image.alternative.end() <= self.document.text_length());
        assert!(image.href.end() <= self.document.text_length());

        if !self.media_group_open {
            self.node_open(b"mediaGroup")?;
            self.content_open()?;
            self.media_group_open = true;
        }

        self.node_open(b"media")?;
        self.media_attributes_write(reference, self.document.span_bytes(image.alternative))?;

        self.media_marks_write(MediaMarks {
            border: reference.attributes.border,
            href: image.href,
        })?;

        self.sink.write(b"}")?;

        let document = self.document;
        let next = document.node(index).sibling_next;

        let continues = next != NODE_NONE
            && self.paragraph_image(next).is_some_and(|ImageSpans { url, .. }| {
                reference_parse(document.span_bytes(url))
                    .is_some_and(|reference_next| self.media_group_fits(next, &reference_next))
            });

        if !continues {
            self.content_close()?;
            self.media_group_open = false;
        }

        Ok(true)
    }

    fn media_single_attributes_write(
        &mut self,
        reference: Option<&MediaReference<'_>>,
    ) -> Result<()> {
        assert!(reference.is_none_or(|reference| reference.attributes.single_width_valid()));

        let attributes = reference.map(|reference| reference.attributes);
        let layout = attributes.and_then(|attributes| attributes.layout);

        self.sink.write(b",\"attrs\":{\"layout\":")?;
        string_write(self.sink, layout.unwrap_or(MEDIA_LAYOUT_DEFAULT))?;

        if let Some(width) = attributes.and_then(|attributes| attributes.single_width) {
            self.sink.write(b",\"width\":")?;
            self.sink.write_u32(width)?;
        }

        if let Some(width_type) = attributes.and_then(|attributes| attributes.single_width_type) {
            self.sink.write(b",\"widthType\":")?;
            string_write(self.sink, width_type)?;
        }

        self.sink.write(b"}")
    }

    fn alternative_write(&mut self, alternative: &[u8]) -> Result<()> {
        if alternative.is_empty() {
            return Ok(());
        }

        self.sink.write(b",\"alt\":")?;

        string_write(self.sink, alternative)
    }

    fn media_attributes_write(
        &mut self,
        reference: &MediaReference<'_>,
        alternative: &[u8],
    ) -> Result<()> {
        assert_ne!(reference.id, []);

        let before = self.sink.length();

        self.media_identity_write(reference)?;
        self.alternative_write(alternative)?;
        self.media_size_write(reference)?;
        self.sink.write(b"}")?;

        assert!(self.sink.length() > before);

        Ok(())
    }

    fn media_identity_write(&mut self, reference: &MediaReference<'_>) -> Result<()> {
        assert_ne!(reference.id, []);

        self.sink.write(b",\"attrs\":{\"type\":")?;
        string_write(self.sink, reference.attributes.kind.unwrap_or(b"file"))?;
        self.sink.write(b",\"id\":")?;
        component_string_write(self.sink, reference.id)?;
        self.sink.write(b",\"collection\":")?;

        component_string_write(self.sink, reference.collection)
    }

    fn media_size_write(&mut self, reference: &MediaReference<'_>) -> Result<()> {
        if let Some(width) = reference.attributes.width {
            self.sink.write(b",\"width\":")?;
            self.sink.write_u32(width)?;
        }

        if let Some(height) = reference.attributes.height {
            self.sink.write(b",\"height\":")?;
            self.sink.write_u32(height)?;
        }

        Ok(())
    }

    fn heading_enter(&mut self, index: u32, level: u8, depth: usize) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(level >= 1);
        assert!(level <= HEADING_LEVEL_MAX);
        assert!(depth < WRAPPER_COUNT_MAX as usize);

        if matches!(self.context(index), Context::Item | Context::Quote) {
            self.wrappers[depth] = Wrapper::HeadingAsParagraph;
            self.node_open(b"paragraph")?;
            self.strong_forced += 1;
        } else {
            self.node_open(b"heading")?;
            self.sink.write(b",\"attrs\":{\"level\":")?;
            self.sink.write_u32(u32::from(level))?;
            self.sink.write(b"}")?;
        }

        self.content_open()
    }

    fn block_quote_enter(&mut self, index: u32, depth: usize) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(depth < WRAPPER_COUNT_MAX as usize);

        let nested = matches!(self.context(index), Context::Item | Context::Quote);
        let transparent = nested || self.subtree_contains_table(index);

        if transparent {
            self.wrappers[depth] = Wrapper::Transparent;

            if self.document.node(index).child_first == NODE_NONE {
                self.paragraph_empty()?;
            }

            return Ok(());
        }

        self.node_open(b"blockquote")?;

        self.content_open()
    }

    fn list_enter(&mut self, index: u32, depth: usize) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(depth >= 1);
        assert!(depth < WRAPPER_COUNT_MAX as usize);

        let NodeKind::List { ordered, start, .. } = self.document.node(index).kind else {
            unreachable!("list writer called on a non-list node");
        };

        let parent_wrapper = self.wrappers[depth - 1];

        let in_task =
            matches!(parent_wrapper, Wrapper::TaskItem | Wrapper::TaskClosed | Wrapper::TaskHolder);

        if in_task {
            assert!(self.list_is_task(index));

            if parent_wrapper == Wrapper::TaskItem {
                self.content_close()?;
                self.wrappers[depth - 1] = Wrapper::TaskClosed;
            }
        }

        let task_list =
            in_task || (self.context(index) != Context::Quote && self.list_is_task(index));

        if task_list {
            self.wrappers[depth] = Wrapper::TaskList;
            self.task_list_identifier += 1;

            self.node_open(b"taskList")?;
            self.sink.write(b",\"attrs\":{\"localId\":\"task-list-")?;
            self.sink.write_u32(self.task_list_identifier)?;
            self.sink.write(b"\"}")?;

            return self.content_open();
        }

        if ordered {
            self.node_open(b"orderedList")?;
            self.sink.write(b",\"attrs\":{\"order\":")?;
            self.sink.write_u32(start)?;
            self.sink.write(b"}")?;
        } else {
            self.node_open(b"bulletList")?;
        }

        self.content_open()
    }

    fn list_item_enter(&mut self, index: u32, task: TaskState, depth: usize) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(self.document.node(index).kind == NodeKind::ListItem { task });
        assert!(depth >= 1);
        assert!(depth < WRAPPER_COUNT_MAX as usize);

        let node = *self.document.node(index);

        if self.wrappers[depth - 1] == Wrapper::TaskList {
            if task == TaskState::None {
                self.wrappers[depth] = Wrapper::TaskHolder;

                return Ok(());
            }

            self.wrappers[depth] = Wrapper::TaskItem;
            self.task_item_identifier += 1;

            self.node_open(b"taskItem")?;
            self.sink.write(b",\"attrs\":{\"localId\":\"task-")?;
            self.sink.write_u32(self.task_item_identifier)?;
            self.sink.write(b"\",\"state\":\"")?;
            self.sink.write(if task == TaskState::Checked { b"DONE" } else { b"TODO" })?;
            self.sink.write(b"\"}")?;

            return self.content_open();
        }

        self.node_open(b"listItem")?;
        self.content_open()?;

        let first = if node.child_first == NODE_NONE {
            NodeKind::Unused
        } else {
            self.document.node(node.child_first).kind
        };

        let glyph: &[u8] = match task {
            TaskState::Checked => GLYPH_CHECKED.as_bytes(),
            TaskState::Unchecked => GLYPH_UNCHECKED.as_bytes(),
            TaskState::None => b"",
        };

        let leads_with_paragraph = matches!(
            first,
            NodeKind::CodeBlock { .. }
                | NodeKind::Heading { .. }
                | NodeKind::HTMLBlock { .. }
                | NodeKind::Paragraph
                | NodeKind::ThematicBreak,
        );

        let glyph_deferred = first == NodeKind::Paragraph && task != TaskState::None;

        if glyph_deferred {
            self.glyph_pending = task;
        } else if !glyph.is_empty() {
            self.paragraph_text(glyph)?;
        } else if leads_with_paragraph {
            assert!(task == TaskState::None);
        } else {
            self.paragraph_empty()?;
        }

        Ok(())
    }

    fn code_block(&mut self, index: u32, language: Span) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(language.end() <= self.document.text_length());
        assert!(self.strong_forced == 0);

        let document = self.document;

        self.node_open(b"codeBlock")?;

        if !language.is_empty() {
            self.sink.write(b",\"attrs\":{\"language\":")?;
            string_write(self.sink, document.span_bytes(language))?;
            self.sink.write(b"}")?;
        }

        self.content_open()?;

        let mut children = document.children(index);

        for _ in 0..document.node_count() {
            let Some(child) = children.next(document) else {
                break;
            };

            if let NodeKind::Text { text, .. } = document.node(child).kind {
                self.text_emit(document.span_bytes(text), Marks::NONE, Span::EMPTY)?;
            }
        }

        self.content_close()
    }

    fn rule(&mut self, index: u32) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(self.array_count > 0);

        if matches!(self.context(index), Context::Item | Context::Quote) {
            return self.paragraph_text(RULE_TEXT.as_bytes());
        }

        self.node_open(b"rule")?;

        self.sink.write(b"}")
    }

    fn table_enter(&mut self, index: u32, depth: usize) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(depth < WRAPPER_COUNT_MAX as usize);

        if self.context(index) != Context::Document {
            self.wrappers[depth] = Wrapper::Transparent;

            return Ok(());
        }

        self.node_open(b"table")?;
        self.sink.write(b",\"attrs\":{\"isNumberColumnEnabled\":false,\"layout\":\"default\"}")?;

        self.content_open()
    }

    fn cell_enter_flat(&mut self, index: u32, depth: usize) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(depth < WRAPPER_COUNT_MAX as usize);

        let node = *self.document.node(index);

        let child_first_inline =
            node.child_first != NODE_NONE && self.document.node(node.child_first).kind.is_inline();

        if child_first_inline {
            self.wrappers[depth] = Wrapper::ParagraphOnly;

            self.node_open(b"paragraph")?;

            return self.content_open();
        }

        self.wrappers[depth] = Wrapper::Transparent;

        Ok(())
    }

    fn cell_enter(&mut self, index: u32, depth: usize) -> Result<()> {
        assert!(index < self.document.node_count());
        assert!(depth < WRAPPER_COUNT_MAX as usize);

        let node = *self.document.node(index);

        let NodeKind::TableCell { colspan, header, .. } = node.kind else {
            unreachable!("cell writer called on a non-cell node");
        };

        assert!(colspan >= 1);

        self.node_open(if header { b"tableHeader" } else { b"tableCell" })?;
        self.sink.write(b",\"attrs\":{\"colspan\":")?;
        self.sink.write_u32(colspan)?;
        self.sink.write(b"}")?;
        self.content_open()?;

        let child_first_inline =
            node.child_first != NODE_NONE && self.document.node(node.child_first).kind.is_inline();

        if child_first_inline {
            self.wrappers[depth] = Wrapper::Paragraph;

            self.node_open(b"paragraph")?;
            self.content_open()?;
        }

        Ok(())
    }

    fn text(&mut self, run: TextRun) -> Result<()> {
        assert!(run.text.end() <= self.document.text_length());
        assert!(run.href.end() <= self.document.text_length());

        let TextRun { href, marks, text } = run;
        let shown = if text.is_empty() { href } else { text };

        self.text_emit(self.document.span_bytes(shown), marks, href)
    }
}
