<p align="center">
    <img alt="docmux" src="https://raw.githubusercontent.com/braycarlson/docmux/main/assets/docmux-wordmark-outline.svg" width="280">
</p>

<p align="center">
    <em>A converter between Markdown, DOCX and Atlassian Document Format for Rust.</em>
</p>

<p align="center">
    <a href="https://github.com/braycarlson/docmux/actions/workflows/ci.yml"><img alt="ci" src="https://img.shields.io/github/actions/workflow/status/braycarlson/docmux/ci.yml?branch=main&amp;style=flat-square&amp;label=ci"></a>
    <a href="https://www.rust-lang.org"><img alt="rust" src="https://img.shields.io/badge/rust-2024-orange.svg?style=flat-square"></a>
    <a href="https://github.com/braycarlson/docmux/blob/main/LICENSE"><img alt="license" src="https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square"></a>
</p>

<br>

docmux reads Markdown, DOCX and Atlassian Document Format (ADF), and can write any of these formats or HTML. ADF is the format in which Confluence and Jira store text. The crate is `no_std`, has no dependencies and does not allocate memory on the heap. A document that exceeds a fixed capacity returns an error.
