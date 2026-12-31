use docmux::{Error, NODE_COUNT_MAX, adf, markdown};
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
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;

const CORPUS_FILE_COUNT_MIN: u32 = 140;

fn corpus_files() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus/adf");

    assert!(root.is_dir());

    let listing = fs::read_dir(&root).unwrap_or_else(|error| panic!("{}: {error}", root.display()));

    let mut files: Vec<PathBuf> = listing
        .map(|entry| entry.unwrap_or_else(|error| panic!("{}: {error}", root.display())).path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
        .collect();

    files.sort();

    assert_ne!(files.len(), 0);

    files
}

#[test]
fn corpus_documents_reach_fixed_points() {
    let _serial = serial();
    let update = env::var("DOCMUX_UPDATE_SNAPSHOTS").is_ok();
    let mut document = DOCUMENT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut workspace = WORKSPACE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut output = OUTPUT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut scratch = SCRATCH.lock().unwrap_or_else(PoisonError::into_inner);
    let files = corpus_files();

    assert!(files.len() > CORPUS_FILE_COUNT_MIN as usize, "corpus holds {} files", files.len());

    let mut mismatches = Vec::new();
    let mut errors = 0usize;

    for path in &files {
        let source = fs::read(path).unwrap();
        let snapshot_path = path.with_extension("md");

        let actual = match guarded(|| adf::read(&source, &mut document)) {
            Ok(()) => {
                let length =
                    guarded(|| markdown::write(&document, &mut output[..])).unwrap() as usize;

                let text = String::from_utf8(output[..length].to_vec()).unwrap();

                fixed_points_check(
                    &mut document,
                    &mut workspace,
                    Buffers { output: &mut output[..], scratch: &mut scratch[..] },
                );

                text
            }
            Err(error) => {
                errors += 1;

                format!("ERROR {error}\n")
            }
        };

        if update {
            fs::write(&snapshot_path, &actual).unwrap();

            continue;
        }

        match fs::read_to_string(&snapshot_path) {
            Ok(expected) if expected == actual => {}
            Ok(_) => mismatches.push(path.display().to_string()),
            Err(error) => mismatches.push(format!("{}: {error}", snapshot_path.display())),
        }
    }

    assert!(errors < files.len());
    assert!(mismatches.is_empty(), "snapshots differ for {mismatches:?}");
}

#[test]
fn node_capacity_is_reported() {
    let _serial = serial();
    let mut document = DOCUMENT.lock().unwrap_or_else(PoisonError::into_inner);
    let paragraph_count = NODE_COUNT_MAX.div_euclid(2) + 1;
    let mut source = String::from(r#"{"version":1,"type":"doc","content":["#);

    for index in 0..paragraph_count {
        let separator = if index == 0 { "" } else { "," };

        write!(
            source,
            r#"{separator}{{"type":"paragraph","content":[{{"type":"text","text":"a"}}]}}"#,
        )
        .unwrap();
    }

    source.push_str("]}");

    let result = guarded(|| adf::read(source.as_bytes(), &mut document));

    assert_eq!(result, Err(Error::NodeCapacity { node_count_max: NODE_COUNT_MAX }));
}
