pub(crate) mod inline;

mod block;
mod punctuation;
mod write;

use crate::bytes::utf8_validate;
use crate::document::Document;
use crate::error::{Error, Result};
use crate::workspace::{PART_BYTES_MAX, Workspace};

pub const INPUT_BYTES_MAX: u32 = PART_BYTES_MAX;

pub use write::write;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    bits: u8,
}

impl Options {
    const ALL: Self = Self {
        bits: Self::AUTOLINKS_RAW.bits
            | Self::STRIKETHROUGH.bits
            | Self::TABLES.bits
            | Self::TASK_ITEMS.bits,
    };

    pub const AUTOLINKS_RAW: Self = Self { bits: 1 << 0 };
    pub const COMMONMARK: Self = Self { bits: 0 };

    pub const GFM: Self = Self {
        bits: Self::AUTOLINKS_RAW.bits
            | Self::STRIKETHROUGH.bits
            | Self::TABLES.bits
            | Self::TASK_ITEMS.bits,
    };

    pub const STRIKETHROUGH: Self = Self { bits: 1 << 1 };
    pub const TABLES: Self = Self { bits: 1 << 2 };
    pub const TASK_ITEMS: Self = Self { bits: 1 << 3 };

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        assert!(other.bits & !Self::ALL.bits == 0);

        self.bits & other.bits == other.bits
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        assert!(other.bits & !Self::ALL.bits == 0);

        Self { bits: self.bits | other.bits }
    }
}

pub fn read(
    source: &[u8],
    options: Options,
    workspace: &mut Workspace,
    document: &mut Document,
) -> Result<()> {
    assert!(Options::ALL.contains(options));

    if source.len() > INPUT_BYTES_MAX as usize {
        return Err(Error::InputCapacity { capacity_bytes: INPUT_BYTES_MAX });
    }

    utf8_validate(source)?;
    document.reset();
    workspace.reset();

    assert!(document.node_count() == 1);
    assert!(workspace.part_length == 0);

    let mut parser = block::BlockParser::new(options);
    let mut start = 0usize;

    for _ in 0..=source.len() {
        let end = source[start..]
            .iter()
            .position(|&byte| matches!(byte, b'\n' | b'\r'))
            .map_or(source.len(), |offset| start + offset);

        parser.line_process(&source[start..end], workspace, document)?;

        if end == source.len() {
            break;
        }

        let crlf = source[end] == b'\r' && source.get(end + 1) == Some(&b'\n');

        start = end + 1 + usize::from(crlf);
    }

    assert!(start <= source.len());

    parser.finish(workspace, document)?;

    assert!(document.node_count() >= 1);
    assert!(document.invariant_violation().is_none());
    debug_assert!(document.links_distinct());

    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::{Options, read, write};
    use crate::test_support::with_workspace;
    use std::string::String;
    use std::vec;

    const FIXED_POINT_SOURCES: &[&str] = &[
        "www.a.co\u{19}n?.\n",
        "- * -\n",
        "```\na\n\n```\n",
        "a  \nb\n",
        "mail a.b@c.de and http://x.y\n",
        "1. a\n\n   b\n",
        "~~~ `\n~~~\n",
        "``` a\\*b&amp;\nx\n```\n",
        "a!<https://x.y>\n",
        "***A**n*\n",
        "___a__/_\n",
        "~b ,~*e*\n",
        "e\rwww.\n",
        "*<w@.l*e\n",
        "**~*e*~**l****\n",
        "**l*****************l******************\u{0}**********3*******************\n",
        "*~****************w*********************s****n******************\n",
        "**~**********<********:l*e******************w*\n",
        "# *.***#***\n",
        "# \u{f}\r#\n",
        "<w\nr>\n-\n",
        "~~~\u{0}`\n",
        "a <)-@-b/.c?> <1@a.b> <x@y>\n",
        "\u{b}\n",
        "a\u{b}\n",
        "| [a](x\\|y) |\n| --- |\n",
        "d**www.g t**\n",
        "d**[a](u) t**\n",
        "+\t<?\n",
        "___W___<h>y\n",
        "a@b.c._ x@.._\n",
        ">g  \n|-\n",
        "a\\\n:-\n",
        "a\\\n :-:\n",
        "**Not_:**Text\n",
        "# M ~#~*v*\n",
        "a ~_~b\n",
        "~>~x\n",
        "~~~\u{c}~`\n",
        "- | c |\n  | - |\n  d\n",
        "**,~e~***~e~*\n",
        ",~@.b ,~*t*\n",
        "a~@b.c.~x\n",
        "e*~~e~~*\n",
        "_<!A>\\\n\u{0}_\n",
        "a\\\n<div>x</div> b\n",
        "-\t[ ]\n",
        "-\t[x] a\n",
        "1.\t \t[ ] b\n",
        "[ ](p)\n",
        "a [ ](p) b [\t](q)\n",
        "9@*.e*<w>e\n",
        "y~@.b ,~*t*\n",
        "y@~~.b~~ ,\n",
        "~ftp://~*\u{0}*\n",
        "x~~ftp://~~y\n",
        "ft~~p://~~y\n",
        "[a](b&#9999;c&amp;)\n",
        "*~****~e~*~*~**\n",
        "**7**.a\n",
        "7*.*a\n",
        "a\\\n7*)*a\n",
        "*~****~****~*****~*e~l**\n",
        "*b*~******<*********~*\u{0}*\n",
        "e*~~*;*.~~*a*\n",
        "___l  \nn__\n\u{0}_\n-\n",
        "# **a\\\nb**\n",
        "#\t*44444444)*<w>\u{0}\n",
        "~e~~&x;~*l*\n",
        "a&b*c;*\n",
        "______`_`` `____`\n`__\n",
        "*[ ~*~]()*\n",
        "- <p\n\n\n-\n",
        "- <div>\n\n- b\n",
        "[~e~**~e~ *w***]()\n",
        "[]()*[]())*\n",
        "[]()\n[0]()\n",
        "a [ ]()\n[0]()\n",
        "~**~e~*@*~e~<~\n",
        "*n*[***\u{14}*****g**[]](*)\n",
        "_<!o@\nV>__\n",
        "<a:?><a:?>\n",
        "********@.c@******************a!*************<w**\u{0}*\n",
        "[![a](s)](h)\n",
        "[x ![a](s) y](h)\n",
        "[0]() [ ]()\n",
        "[*<ic:> n*]()8\n",
        "[*<ic:>i*:<r> ](g)\n",
        "*l *e*~***e*(http://.e** ,~*e**\n",
        ">[\t]()\n<!-->\n",
        "~************<****** **\u{0}***********D**\u{0}*,~<u>e\n",
        "**~*n*,~**a****\n",
        "*~0<w>**~*s**\n",
        "~l~*<A>\nm*\n",
        "[(  \n]()[\t  \n]()\n",
        "_![]()[]()\n[]()_\n",
        "[*<w.:><* <u>]()\n",
        "[*<w.:><* <u>e](t)\n",
        "<w>\t\\\n\u{0}\n",
        "[I\t]()\t  \n\u{1}\n",
        "*A*<u>  \n\u{0}\n-\n",
        "*a[b ](u)*[](u)x\n",
        "*>[>\n]()*[]()[]()\u{14}",
        "*[0]()\n[]()*\n",
        "*[a][r] [b][r]*\n\n[r]: u\n",
        "*[0][r]\n[][r]*\n\n[r]: u\n",
        "[a <http://x.y> b](u)\n",
        "[,<w.:>]()\n",
        "**~**~*\u{1}\n<*~e~http://.n*~",
        "~:~_**D~**~a_e :~_**e**\n",
        "[]()[>]()\n",
        "[](u)[a](v)\n",
        "[*l**n<ic:> a*****]()8\n",
        "~************<****** **\n",
        "[0]() []()\n",
        "*[~@~**~*~ \0**]()!*\n",
        "[~<w.:>~~<~*w*](p)\n",
        "e~*~*~***~~*****~*p*\n",
        "| `a\\\\|b` | c\\\\\\|d |\n| - | - |\n",
        "*\\~*\\~\\~~~\\*e~~l\n",
    ];

    fn round_trip(source: &str) -> String {
        with_workspace(|workspace, document| {
            read(source.as_bytes(), Options::GFM, workspace, document).unwrap();

            let mut output = vec![0u8; 1 << 16];
            let length = write(document, &mut output).unwrap() as usize;

            String::from_utf8(output[..length].to_vec()).unwrap()
        })
    }

    fn assert_stable(source: &str) {
        let first = round_trip(source);

        assert_eq!(first, source);

        let second = round_trip(&first);

        assert_eq!(second, first);
    }

    #[test]
    fn options_compose() {
        assert!(Options::GFM.contains(Options::TABLES));
        assert!(!Options::COMMONMARK.contains(Options::TABLES));
        assert_eq!(Options::COMMONMARK.union(Options::TABLES), Options::TABLES);
    }

    #[test]
    fn headings_and_paragraphs() {
        assert_stable("# Title\n\nSome text here.\n\n## Second\n\nMore text.\n");
        assert_eq!(round_trip("Title\n=====\n\nSub\n---\n"), "# Title\n\n## Sub\n");
        assert_eq!(round_trip("# Closed ##\n"), "# Closed\n");
        assert_eq!(round_trip("line one\nline two\n"), "line one line two\n");
    }

    #[test]
    fn emphasis_and_code() {
        assert_stable("This is **bold** and *italic* and ~~gone~~ and `code`.\n");
        assert_eq!(round_trip("***both***\n"), "***both***\n");
        assert_eq!(round_trip("__bold__ _em_\n"), "**bold** *em*\n");
        assert_eq!(round_trip("a * b * c\n"), "a \\* b \\* c\n");
        assert_eq!(round_trip("`` a`b ``\n"), "``a`b``\n");
        assert_eq!(round_trip("**bold *nested* bold**\n"), "**bold *nested* bold**\n");
        assert_eq!(round_trip("** not bold **\n"), "\\*\\* not bold \\*\\*\n");
    }

    #[test]
    fn punctuation_matches_unicode_categories() {
        let ranges = super::punctuation::PUNCTUATION_RANGES;

        assert!(ranges.iter().all(|&(first, last)| first <= last));
        assert!(ranges.windows(2).all(|pair| {
            matches!(pair, [(_, left_last), (right_first, _)] if left_last + 1 < *right_first)
        }));

        for character in ['!', '~', '\u{a7}', '\u{60c}', '\u{964}', '\u{e4f}', '\u{20ac}', '\u{a9}']
        {
            assert!(super::inline::is_punctuation_char(character), "{character:?}");
        }

        for character in ['a', '0', '\u{e9}', '\u{663}', '\u{4e00}', ' ', '\u{a0}', '\u{b}'] {
            assert!(!super::inline::is_punctuation_char(character), "{character:?}");
        }

        assert_eq!(round_trip("*a*\u{60c}b\n"), "*a*\u{60c}b\n");
        assert_eq!(round_trip("a*\u{964}b*\n"), "a\\*\u{964}b\\*\n");
    }

    #[test]
    fn writer_output_is_a_fixed_point() {
        for source in FIXED_POINT_SOURCES {
            let first = round_trip(source);
            let second = round_trip(&first);

            assert_eq!(second, first, "{source:?}");
        }
    }

    #[test]
    fn writer_canonical_forms() {
        assert_eq!(round_trip("```\na\n\n```\n"), "```\na\n\n```\n");
        assert_eq!(round_trip("- * -\n"), "- * -\n");
        assert_eq!(round_trip("***a***b\n"), "***a***b\n");
        assert_eq!(round_trip("<)-@-b/.c?>\n"), "\\<)-\\@-b/.c?>\n");
        assert_eq!(round_trip("<x@y>\n"), "[x@y](mailto:x@y)\n");
        assert_eq!(round_trip("a\u{b}\n"), "a\u{b}\n");
        assert_eq!(round_trip("d **[a](u) t**\n"), "d **[a](u) t**\n");
        assert_eq!(round_trip("___W___<h>y\n"), "***W***<h>y\n");
        assert_eq!(round_trip("***W***<h>y\n"), "***W***<h>y\n");
        assert_eq!(round_trip("a\\_@b.c\n"), "a_\\@b.c\n");
        assert_eq!(round_trip("a\\.b@c.d\n"), "a.[b@c.d](mailto:b@c.d)\n");
        assert_eq!(round_trip("~~~ ~`\nx\n~~~\n"), "~~~ ~`\nx\n~~~\n");
        assert_eq!(round_trip("> g\\\n> \\|-\n"), "> g\\\n> \\|-\n");
        assert_eq!(round_trip("a@b.c.\\_\n"), "[a@b.c](mailto:a@b.c).\\_\n");
        assert_eq!(round_trip("[a\u{a0}b]\n\n[a b]: /u\n"), "\\[a\u{a0}b\\]\n");
        assert_eq!(round_trip("[a  b]\n\n[a\tb]: /u\n"), "[a  b](/u)\n");
        assert_eq!(round_trip("| [a](x\\|y) |\n| --- |\n"), "| [a](x\\|y) |\n| --- |\n");
        assert_eq!(round_trip("# a\r# b\rc\r\nd\n"), "# a\n\n# b\n\nc d\n");
        assert_eq!(round_trip("-\t[ ]\n"), "- [ ]\n");
        assert_eq!(round_trip("-\t[x] a\n"), "- [x] a\n");
        assert_eq!(round_trip("[ ](p)\n"), "[ ](p)\n");
        assert_eq!(round_trip("**6.** a\n"), "**6.** a\n");
        assert_eq!(round_trip("\\~~~a~~\n"), "\\~~~a~~\n");
        assert_eq!(round_trip("| `a\\\\|b` |\n| - |\n"), "| `a\\\\|b` |\n| --- |\n");
        assert_eq!(round_trip("1234567890. a\n"), "1234567890. a\n");
        assert_eq!(round_trip("a&b*c;*\n"), "a\\&b*c;*\n");
        assert_eq!(round_trip("``` _``   ```\n"), "``` _``   ```\n");
        assert_eq!(round_trip("*[ ~*~]()*\n"), "[ *~~\\*~~*]()\n");
        assert_eq!(round_trip("- <div>\n\n- b\n"), "- <div>\n\n- b\n");
        assert_eq!(round_trip("[~e~**~e~ *w***]()\n"), "[~~e**e**~~ ***w***]()\n");
        assert_eq!(round_trip("[]()*[]())*\n"), "[]()*)*\n");
        assert_eq!(round_trip("[]()\n[0]()\n"), "[]() [0]()\n");
        assert_eq!(round_trip("a [ ]()\n[0]()\n"), "a [ ]() [0]()\n");
        assert_eq!(round_trip("~**~e~*@*~e~<~\n"), "~~\\*\\*e\\@e\\<~~\n");
        assert_eq!(round_trip("*n[**a**](*)*[**g**](*)\n"), "*n[**a**](*)*[**g**](*)\n");
        assert_eq!(round_trip("_<!o@\nV>__\n"), "\\<!o@ V>\\_\n");
        assert_eq!(round_trip("[a](u)[**b**](u) [c](v)\n"), "[a**b**](u) [c](v)\n");
        assert_eq!(round_trip("a[ b](u)\n"), "a[ b](u)\n");
        assert_eq!(round_trip("[![a](s)](h)\n"), "[![a](s)](h)\n");
        assert_eq!(round_trip("[0]() [ ]()\n"), "[0]() [ ]()\n");
        assert_eq!(round_trip("[x ![a](s) y](h)\n"), "[x ](h)[![a](s)](h)[ y](h)\n");
        assert_eq!(round_trip("**a**[**b**](x)c\n"), "**a**[**b**](x)c\n");
        assert_eq!(round_trip("**a.**[c](z)\n"), "**a.**[c](z)\n");
        assert_eq!(round_trip("[**a:**](x)b\n"), "[**a:**](x)b\n");
        assert_eq!(round_trip("*a**b***c**d**\n"), "*a**b***c**d**\n");
        assert_eq!(round_trip("*~****~e~*~*~**\n"), "*\\~**~~e~~***~~**\\***~~\n");
        assert_eq!(round_trip("[a](b\\&#9999;c)\n"), "[a](b\\&#9999;c)\n");
    }

    #[test]
    fn links_and_images() {
        assert_stable("A [link](https://example.com) and ![alt](img.png) here.\n");
        assert_eq!(round_trip("[ref][r]\n\n[r]: https://x.y/z\n"), "[ref](https://x.y/z)\n");
        assert_eq!(round_trip("<https://a.b/c>\n"), "[https://a.b/c](https://a.b/c)\n");
        assert_eq!(round_trip("see https://a.b/c.\n"), "see [https://a.b/c](https://a.b/c).\n");
        assert_eq!(round_trip("[**bold** link](u)\n"), "[**bold** link](u)\n");
        assert_eq!(round_trip("[a](<b c> \"t\")\n"), "[a](<b c>)\n");
        assert_eq!(round_trip("[a](foo(and(bar)))\n"), "[a](foo\\(and\\(bar\\)\\))\n");
        assert_eq!(round_trip("[a](foo\\bar)\n"), "[a](foo\\\\bar)\n");
        assert_eq!(round_trip("[a](<b)c>)\n"), "[a](b\\)c)\n");
        assert_eq!(round_trip("[a](x\\ y)\n"), "\\[a\\](x\\\\ y)\n");
        assert_eq!(round_trip("[a](<b\\c d>)\n"), "[a](<b\\\\c d>)\n");
        assert_eq!(round_trip("*x~~y~~*~~z~~\n"), "*x~~y~~*~~z~~\n");
        assert_eq!(round_trip("_x**y**_**z**\n"), "_x**y**_**z**\n");
        assert_eq!(round_trip("__x*y*__*z*\n"), "__x*y*__*z*\n");
    }

    #[test]
    fn lists() {
        assert_stable("- one\n- two\n  - nested\n  - again\n- three\n");
        assert_stable("1. first\n2. second\n3. third\n");
        assert_eq!(round_trip("3) a\n4) b\n"), "3. a\n4. b\n");
        assert_stable("- [ ] todo\n- [x] done\n");

        assert_eq!(
            round_trip("- para one\n\n  para two\n- next\n"),
            "- para one\n\n  para two\n\n- next\n",
        );

        assert_stable("- para one\n\n  para two\n\n- next\n");
        assert_stable("- tight\n  - nested\n- items\n");
        assert_eq!(round_trip("- a\n\n\n- b\n"), "- a\n\n- b\n");
        assert_eq!(round_trip("- a\n* b\n"), "- a\n\n* b\n");
        assert_eq!(round_trip("- a\nlazy\n"), "- a lazy\n");
        assert_eq!(round_trip("- a\n\nb\n"), "- a\n\nb\n");

        assert_eq!(
            round_trip("1. a\n\n   ```\n   code\n   ```\n"),
            "1. a\n\n   ```\n   code\n   ```\n",
        );
    }

    #[test]
    fn block_quotes_and_code() {
        assert_eq!(round_trip("> quoted\n> more\n"), "> quoted more\n");
        assert_stable("> level one\n>\n> > level two\n");
        assert_stable("```rust\nfn main() {}\n```\n");
        assert_eq!(round_trip("    indented\n    code\n"), "```\nindented\ncode\n```\n");
        assert_eq!(round_trip("~~~\nx\n~~~\n"), "```\nx\n```\n");
        assert_eq!(round_trip("```\na ``` b\n```\n"), "````\na ``` b\n````\n");
        assert_stable("> - item\n> - item\n");
    }

    #[test]
    fn tables_and_breaks() {
        assert_stable("| a | b |\n| --- | :-: |\n| 1 | 2 |\n");
        assert_eq!(round_trip("a|b\n-|-\n1|2\n"), "| a | b |\n| --- | --- |\n| 1 | 2 |\n");
        assert_eq!(round_trip("| a |\n| - |\n| x \\| y |\n"), "| a |\n| --- |\n| x \\| y |\n");
        assert_stable("first\\\nsecond\n");
        assert_eq!(round_trip("first  \nsecond\n"), "first\\\nsecond\n");
        assert_stable("above\n\n---\n\nbelow\n");
        assert_eq!(round_trip("* * *\n"), "---\n");
    }

    #[test]
    fn escapes_and_entities() {
        assert_eq!(round_trip("\\*literal\\*\n"), "\\*literal\\*\n");
        assert_eq!(round_trip("&amp; &lt; &copy; &#65;\n"), "& \\< \u{a9} A\n");
        assert_eq!(round_trip("\\# not heading\n"), "\\# not heading\n");
        assert_eq!(round_trip("1\\. not list\n"), "1\\. not list\n");
    }

    #[test]
    fn rejects_invalid_utf8() {
        with_workspace(|workspace, document| {
            let result = read(b"\xff\xfe", Options::GFM, workspace, document);

            assert!(result.is_err());
        });
    }
}
