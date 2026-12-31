#![no_std]
#![forbid(unsafe_code)]

pub mod adf;
pub mod document;
pub mod docx;
pub mod error;
pub mod html;
pub mod markdown;
pub mod workspace;

mod bytes;
mod entities;
mod inflate;
mod json;
mod xml;
mod zip;

pub use document::{
    Alignment,
    Children,
    DEPTH_MAX,
    Document,
    HEADING_LEVEL_MAX,
    Marks,
    NODE_COUNT_MAX,
    NODE_NONE,
    NODE_ROOT,
    Node,
    NodeKind,
    Span,
    TABLE_COLSPAN_MAX,
    TEXT_BYTES_MAX,
    TaskState,
    TextRun,
    Walk,
    WalkEvent,
};
pub use error::{Error, Result};
pub use workspace::Workspace;

#[cfg(test)]
pub(crate) mod test_support {
    extern crate std;

    use crate::document::Document;
    use crate::workspace::Workspace;
    use std::vec;

    pub(crate) fn with_document<R, F: FnOnce(&mut Document) -> R>(body: F) -> R {
        let mut documents = vec![Document::EMPTY].into_boxed_slice();

        let document = &mut documents[0];

        document.reset();

        assert!(document.node_count() == 1);
        assert!(document.text_length() == 1);

        body(document)
    }

    pub(crate) fn with_workspace<R, F: FnOnce(&mut Workspace, &mut Document) -> R>(body: F) -> R {
        let mut workspaces = vec![Workspace::EMPTY].into_boxed_slice();
        let mut documents = vec![Document::EMPTY].into_boxed_slice();

        let workspace = &mut workspaces[0];
        let document = &mut documents[0];

        workspace.reset();
        document.reset();

        assert!(document.node_count() == 1);
        assert!(workspace.part_length == 0);

        body(workspace, document)
    }
}
