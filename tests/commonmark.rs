use docmux::html::{self, HTMLRaw};
use docmux::markdown::{self, Options};
use docmux::{Document, Workspace};
use docmux_support::{
    Buffers,
    DOCUMENT,
    OUTPUT,
    SCRATCH,
    WORKSPACE,
    fixed_points_check,
    guarded,
    serial,
};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::str;
use std::sync::PoisonError;

const EXAMPLE_COUNT_MIN: u32 = 600;
const FENCE: &str = "````````````````````````````````";

#[derive(Debug)]
struct Example {
    html: String,
    markdown: String,
    number: u32,
    section: String,
}

#[derive(Clone, Copy, Debug)]
struct Suite {
    failures_name: &'static str,
    options: Options,
    raw: HTMLRaw,
    specification_name: &'static str,
}

fn example_parse(lines: &mut str::Lines<'_>) -> (String, String) {
    let mut example_html = String::new();
    let mut example_markdown = String::new();
    let mut in_html = false;

    for line in lines.by_ref() {
        if line == FENCE {
            break;
        }

        let separator = line == "." && !in_html;

        if separator {
            in_html = true;

            continue;
        }

        let target = if in_html { &mut example_html } else { &mut example_markdown };

        target.push_str(&line.replace('\u{2192}', "\t"));
        target.push('\n');
    }

    assert!(in_html, "example has no separator: {example_markdown}");
    assert_ne!(example_markdown, "");

    (example_html, example_markdown)
}

fn examples_parse(specification: &str) -> Vec<Example> {
    assert_ne!(specification, "");

    let mut examples = Vec::new();
    let mut section = String::new();
    let mut lines = specification.lines();
    let mut number = 0u32;

    for _ in 0..specification.len() {
        let Some(line) = lines.next() else {
            break;
        };

        let heading = line.starts_with("## ") || line.starts_with("# ");

        if heading {
            line.trim_start_matches('#').trim().clone_into(&mut section);

            continue;
        }

        if !line.starts_with(FENCE) {
            continue;
        }

        if !line.contains("example") {
            continue;
        }

        let disabled = line.contains("disabled");
        let (html, markdown) = example_parse(&mut lines);

        if disabled {
            continue;
        }

        assert_ne!(section, "");

        number += 1;
        examples.push(Example { html, markdown, number, section: section.clone() });
    }

    assert!(!examples.is_empty());
    assert!(number as usize == examples.len());

    examples
}

#[derive(Debug, PartialEq, Eq)]
enum Item {
    Block(String),
    Text { formats: BTreeSet<String>, text: String },
}

fn entity_decode(text: &str) -> String {
    let decoded = text
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#39;", "'")
        .replace("&amp;", "&");

    assert!(decoded.len() <= text.len());

    decoded
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;

    while index < bytes.len() {
        let hex = bytes.get(index + 1..index + 3).and_then(|pair| str::from_utf8(pair).ok());

        match (bytes[index], hex.and_then(|pair| u8::from_str_radix(pair, 16).ok())) {
            (b'%', Some(value)) => {
                out.push(value);
                index += 3;
            }
            (byte, _) => {
                out.push(byte);
                index += 1;
            }
        }
    }

    assert!(index == bytes.len());
    assert!(out.len() <= bytes.len());

    String::from_utf8_lossy(&out).into_owned()
}

fn attribute(tag: &str, name: &'static str) -> Option<String> {
    assert!(tag.starts_with('<'));
    assert_ne!(name, "");

    let key = format!(" {name}=\"");
    let start = tag.find(&key)? + key.len();
    let end = tag[start..].find('"')? + start;

    Some(entity_decode(&tag[start..end]))
}

fn tag_name(tag: &str) -> (bool, &str) {
    assert!(tag.starts_with('<'));

    let closing = tag.starts_with("</");
    let body = tag.trim_start_matches('<').trim_start_matches('/');
    let name_length = body.find([' ', '>', '/']).unwrap_or(body.len());

    assert!(name_length <= body.len());

    (closing, &body[..name_length])
}

fn tag_normalize(tag: &str) -> String {
    assert!(tag.starts_with('<'));

    let (closing, name) = tag_name(tag);
    let mut normalized = String::from(if closing { "/" } else { "" });

    normalized.push_str(name);

    for key in ["start", "align", "class", "src", "alt", "checked", "colspan"] {
        if let Some(value) = attribute(tag, key) {
            let decoded = if key == "src" { percent_decode(&value) } else { value };

            normalized.push(' ');
            normalized.push_str(key);
            normalized.push('=');
            normalized.push_str(&decoded);
        }
    }

    assert_ne!(normalized, "");
    assert!(normalized.len() >= name.len());

    normalized
}

fn whitespace_collapse(text: &str) -> String {
    let core = text.split_whitespace().collect::<Vec<_>>().join(" ");

    assert!(core.len() <= text.len());

    if core.is_empty() {
        return String::new();
    }

    let leading = text.starts_with(char::is_whitespace);
    let trailing = text.ends_with(char::is_whitespace);

    let collapsed =
        format!("{}{core}{}", if leading { " " } else { "" }, if trailing { " " } else { "" });

    assert!(collapsed.len() <= text.len());

    collapsed
}

fn html_items(html: &str) -> Vec<Item> {
    let mut items = Vec::new();
    let mut formats: Vec<String> = Vec::new();
    let mut hrefs: Vec<String> = Vec::new();
    let mut in_pre = false;
    let mut rest = html;

    for _ in 0..html.len() {
        let (text, after) = rest.find('<').map_or((rest, ""), |index| rest.split_at(index));

        if !text.is_empty() {
            let decoded = entity_decode(text);
            let cleaned = if in_pre { decoded } else { whitespace_collapse(&decoded) };

            if !cleaned.is_empty() {
                let mut set: BTreeSet<String> = formats.iter().cloned().collect();

                if let Some(href) = hrefs.last() {
                    let _inserted = set.insert(format!("a={}", percent_decode(href)));
                }

                items.push(Item::Text { formats: set, text: cleaned });
            }
        }

        if after.is_empty() {
            break;
        }

        let end = after.find('>').map_or(after.len(), |index| index + 1);

        assert!(end >= 1);

        let tag = &after[..end];
        rest = &after[end..];

        let (closing, name) = tag_name(tag);

        match name {
            "em" | "strong" | "del" | "code" if !in_pre => {
                if closing {
                    if let Some(position) = formats.iter().rposition(|format| *format == name) {
                        let _removed = formats.remove(position);
                    }
                } else {
                    formats.push(name.to_owned());
                }
            }
            "a" => {
                if closing {
                    let _popped = hrefs.pop();
                } else {
                    hrefs.push(attribute(tag, "href").unwrap_or_default());
                }
            }
            _ => {
                if name == "pre" {
                    in_pre = !closing;
                }

                items.push(Item::Block(tag_normalize(tag)));
            }
        }
    }

    items_merge(items)
}

fn items_merge(items: Vec<Item>) -> Vec<Item> {
    assert!(items.iter().all(|item| !matches!(item, Item::Text { text, .. } if text.is_empty())));

    let item_count = items.len();
    let mut merged: Vec<Item> = Vec::new();

    for item in items {
        match (merged.last_mut(), item) {
            (
                Some(Item::Text { formats, text }),
                Item::Text { formats: formats_next, text: text_next },
            ) if *formats == formats_next => {
                text.push_str(&text_next);
            }
            (_, other) => merged.push(other),
        }
    }

    for item in &mut merged {
        if let Item::Text { text, .. } = item {
            *text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        }
    }

    merged.retain(|item| !matches!(item, Item::Text { text, .. } if text.is_empty()));

    assert!(merged.len() <= item_count);

    merged
}

fn utf8_string(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap_or_else(|error| panic!("output is not UTF-8: {error}"))
}

fn inline_tags_balanced(html: &str) -> bool {
    let pairs = [
        ("<a href=", "</a>"),
        ("<code", "</code>"),
        ("<del>", "</del>"),
        ("<em>", "</em>"),
        ("<strong>", "</strong>"),
    ];

    assert!(pairs.iter().all(|(open, close)| open.starts_with('<') && close.starts_with("</")));

    pairs.iter().all(|(open, close)| html.matches(open).count() == html.matches(close).count())
}

fn convert(source: &str, options: Options, raw: HTMLRaw) -> Option<(String, String, String)> {
    assert!(options == Options::COMMONMARK || options == Options::GFM);
    assert!(raw != HTMLRaw::Escape);

    let mut document = DOCUMENT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut workspace = WORKSPACE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut output = OUTPUT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut scratch = SCRATCH.lock().unwrap_or_else(PoisonError::into_inner);

    guarded(|| markdown::read(source.as_bytes(), options, &mut workspace, &mut document)).ok()?;
    let html_length = guarded(|| html::write(&document, raw, &mut output[..])).ok()? as usize;

    assert!(html_length <= output.len());

    let html_text = utf8_string(&output[..html_length]);

    let escaped_length =
        guarded(|| html::write(&document, HTMLRaw::Escape, &mut scratch[..])).ok()? as usize;

    let escaped = utf8_string(&scratch[..escaped_length]);

    assert!(inline_tags_balanced(&escaped), "unbalanced inline tags in {escaped}");

    let buffers = Buffers { output: &mut output[..], scratch: &mut scratch[..] };
    let (written, again) = markdown_round_trip(&mut document, &mut workspace, options, buffers)?;

    Some((html_text, written, again))
}

fn markdown_round_trip(
    document: &mut Document,
    workspace: &mut Workspace,
    options: Options,
    buffers: Buffers<'_>,
) -> Option<(String, String)> {
    assert!(options == Options::COMMONMARK || options == Options::GFM);
    assert_ne!(buffers.output, []);
    assert_ne!(buffers.scratch, []);

    let Buffers { output, scratch } = buffers;
    let markdown_length = guarded(|| markdown::write(document, scratch)).ok()? as usize;

    assert!(markdown_length <= scratch.len());

    let written = utf8_string(&scratch[..markdown_length]);

    guarded(|| markdown::read(&scratch[..markdown_length], options, workspace, document)).ok()?;

    let again_length = guarded(|| markdown::write(document, output)).ok()? as usize;

    assert!(again_length <= output.len());

    let again = utf8_string(&output[..again_length]);

    fixed_points_check(document, workspace, Buffers { output, scratch });

    Some((written, again))
}

fn known_failures_read(path: &str) -> BTreeMap<u32, String> {
    assert_ne!(path, "");

    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => panic!("{path}: {error}"),
    };

    let known: BTreeMap<u32, String> = text
        .lines()
        .filter_map(|line| {
            let (number, reason) = line.split_once(' ')?;

            Some((number.parse().ok()?, reason.to_owned()))
        })
        .collect();

    assert!(known.keys().all(|number| *number >= 1));

    known
}

fn examples_run(
    examples: &[Example],
    suite: Suite,
    details: &mut BTreeMap<u32, String>,
) -> BTreeMap<u32, String> {
    assert!(!examples.is_empty());
    assert!(suite.options == Options::GFM || suite.options == Options::COMMONMARK);

    let suite_gfm = suite.options == Options::GFM;
    let mut failing: BTreeMap<u32, String> = BTreeMap::new();

    for example in examples {
        assert!(example.number >= 1);

        let extension = example.section.contains("(extension)");
        let plain_section = suite_gfm && !extension;

        let (options, raw) = if plain_section {
            (Options::COMMONMARK, HTMLRaw::Allow)
        } else {
            (suite.options, suite.raw)
        };

        let Some((html_text, written, again)) = convert(&example.markdown, options, raw) else {
            let _previous = failing
                .insert(example.number, format!("{}: read or write failed", example.section));

            continue;
        };

        if html_items(&html_text) != html_items(&example.html) {
            let _reason =
                failing.insert(example.number, format!("{}: html differs", example.section));

            let _detail = details.insert(example.number, format!("--- ours\n{html_text}"));

            continue;
        }

        if written != again {
            let _reason =
                failing.insert(example.number, format!("{}: round trip unstable", example.section));

            let _detail =
                details.insert(example.number, format!("--- first\n{written}--- second\n{again}"));
        }
    }

    assert!(failing.len() <= examples.len());

    failing
}

fn suite_run(suite: Suite) {
    assert_ne!(suite.failures_name, "");
    assert_ne!(suite.specification_name, "");

    let _serial = serial();
    let root = env!("CARGO_MANIFEST_DIR");
    let specification_path = format!("{root}/tests/corpus/{}", suite.specification_name);

    let specification = fs::read_to_string(&specification_path)
        .unwrap_or_else(|error| panic!("{specification_path}: {error}"));

    let failures_path = format!("{root}/tests/corpus/{}", suite.failures_name);
    let known = known_failures_read(&failures_path);
    let examples = examples_parse(&specification);

    assert!(
        examples.len() > EXAMPLE_COUNT_MIN as usize,
        "specification parsed {} examples",
        examples.len(),
    );

    let mut details: BTreeMap<u32, String> = BTreeMap::new();
    let failing = examples_run(&examples, suite, &mut details);

    if env::var("DOCMUX_UPDATE_KNOWN_FAILURES").is_ok() {
        let mut text = String::new();

        for (number, reason) in &failing {
            text.push_str(&number.to_string());
            text.push(' ');
            text.push_str(reason);
            text.push('\n');
        }

        fs::write(&failures_path, text).unwrap_or_else(|error| panic!("{failures_path}: {error}"));
    }

    let unexpected: Vec<_> =
        failing.iter().filter(|(number, _)| !known.contains_key(number)).collect();

    let fixed: Vec<_> = known.keys().filter(|number| !failing.contains_key(number)).collect();
    let passing = examples.len() - failing.len();

    println!("{}: {passing} of {} examples pass", suite.specification_name, examples.len());

    let verbose = env::var("DOCMUX_SPEC_VERBOSE").is_ok();

    for (number, reason) in
        failing.iter().filter(|(number, _)| verbose || !known.contains_key(number))
    {
        let example = &examples[usize::try_from(*number - 1).unwrap_or(0)];

        println!(
            "\nfailure {number} ({reason})\n--- markdown\n{}--- expected\n{}{}",
            example.markdown,
            example.html,
            details.get(number).map_or("", String::as_str),
        );
    }

    assert!(unexpected.is_empty(), "{} unexpected failures", unexpected.len());
    assert!(fixed.is_empty(), "examples now pass and must leave the known-failure list: {fixed:?}");
}

#[test]
fn commonmark_specification() {
    suite_run(Suite {
        failures_name: "commonmark-known-failures.txt",
        options: Options::COMMONMARK,
        raw: HTMLRaw::Allow,
        specification_name: "commonmark-spec.txt",
    });
}

#[test]
fn gfm_specification() {
    suite_run(Suite {
        failures_name: "gfm-known-failures.txt",
        options: Options::GFM,
        raw: HTMLRaw::AllowFiltered,
        specification_name: "gfm-spec.txt",
    });
}
