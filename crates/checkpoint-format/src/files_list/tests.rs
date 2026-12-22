use super::*;
use crate::{canonical_bytes, parse_json, sha256_hex};

fn row(path: &str) -> JsonValue {
    let mut row = JsonObject::from([("path", JsonValue::from(path))]);
    if path.starts_with("link") {
        row.set("kind", JsonValue::from("link"));
        row.set("target", JsonValue::from("to"));
    } else {
        row.set("kind", JsonValue::from("file"));
        row.set("hash", JsonValue::from(sha256_hex(path.as_bytes())));
        row.set("mode", JsonValue::Int(0o644));
        row.set("size", JsonValue::Int(path.len() as i64));
    }
    JsonValue::Object(row)
}

/// Rows as their canonical text: what counts is what is stored.
fn text(rows: &[JsonValue]) -> Vec<String> {
    rows.iter().map(|row| canonicalize(row).unwrap()).collect()
}

/// Numbered names, in order.
fn rows(count: usize) -> Vec<JsonValue> {
    (0..count).map(|n| row(&format!("f{n:07}"))).collect()
}

/// The objects a list was stored as, in the order they were written.
#[derive(Default)]
struct Stored(Vec<(ContentHash, Vec<u8>)>);

impl Stored {
    fn put(&mut self, bytes: &[u8]) -> ContentHash {
        let hash = ContentHash::new(sha256_hex(bytes)).unwrap();
        self.0.push((hash.clone(), bytes.to_vec()));
        hash
    }

    fn put_text(&mut self, text: &str) -> String {
        self.put(text.as_bytes()).into_string()
    }

    fn get(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        let held = self.0.iter().find(|(held, _)| held == hash);
        held.map(|(_, bytes)| bytes.clone())
            .ok_or_else(|| refusal("cas/missing-object", hash.to_string(), JsonObject::new()))
    }

    fn write(&mut self, files: &[JsonValue], cuts: &dyn Fn(&str, usize) -> bool) -> List {
        let (key, rows) = write_list_cut_by(files, cuts, &mut |bytes| Ok(self.put(bytes))).unwrap();
        List::take_from(&mut JsonObject::from([(key, rows)])).unwrap()
    }

    fn read(&self, list: List) -> Result<Vec<JsonValue>, CheckpointError> {
        let mut told = Told::default();
        ListWalk::new(|hash: &ContentHash| self.get(hash)).walk(list, &mut told)?;
        Ok(told.files)
    }
}

/// Collects what a walk tells; goes on past broken parts if asked to.
#[derive(Default)]
struct Told {
    files: Vec<JsonValue>,
    entered: usize,
    again: usize,
    go_on: bool,
    broken: Vec<(String, &'static str)>,
}

impl ListVisit<CheckpointError> for Told {
    fn files(&mut self, rows: Vec<JsonValue>) -> Result<(), CheckpointError> {
        self.files.extend(rows);
        Ok(())
    }
    fn enter(&mut self, _: &PartRef, _: &Covers) -> Result<(), CheckpointError> {
        self.entered += 1;
        Ok(())
    }
    fn again(&mut self, _: &PartRef) -> Result<(), CheckpointError> {
        self.again += 1;
        Ok(())
    }
    fn broken(
        &mut self,
        _: &PartRef,
        covers: &Covers,
        error: CheckpointError,
    ) -> Result<(), CheckpointError> {
        if !self.go_on {
            return Err(error);
        }
        self.broken.push((covers.to_string(), error.code));
        Ok(())
    }
}

/// How many levels of parts are below `list`.
fn levels(stored: &Stored, list: &List) -> usize {
    match list {
        List::Files(_) => 0,
        List::Parts(parts) => {
            let deepest = parts
                .iter()
                .map(|part| {
                    levels(
                        stored,
                        &List::from_part(&stored.get(&part.hash).unwrap()).unwrap(),
                    )
                })
                .max();
            1 + deepest.unwrap()
        }
    }
}

fn parts(text: &str) -> List {
    List::take_from(&mut parse_json(text).unwrap().into_object().unwrap()).unwrap()
}

/// FROZEN: computed by another program from docs/STORE-FORMAT.md §13 alone.
/// A change here is a new codec. `paths` are the rows, which are made as
/// [`row`] does; `parts` are the ids in the order of writing.
#[test]
fn golden_lists_have_these_ids() {
    let golden = parse_json(include_str!("golden.json")).unwrap();
    let cases = golden.as_array().unwrap();
    assert_eq!(cases.len(), 7);
    for case in cases {
        let case = case.as_object().unwrap();
        let texts = |key| {
            let list = case.get(key).and_then(JsonValue::as_array).unwrap();
            list.iter()
                .map(|text| text.as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let name = case.get("name").and_then(JsonValue::as_str).unwrap();
        let files: Vec<JsonValue> = texts("paths").iter().map(|path| row(path)).collect();

        let mut stored = Stored::default();
        let (key, top) = write_list(&files, &mut |bytes| Ok(stored.put(bytes))).unwrap();
        let ids: Vec<&str> = stored.0.iter().map(|(hash, _)| hash.as_str()).collect();
        assert_eq!(ids, texts("parts"), "{name}");

        let payload = JsonObject::from([
            (key, top.clone()),
            (
                "ignore",
                parse_json(r#"{"patterns":["target/"],"source":".ckptignore"}"#).unwrap(),
            ),
            (
                "root_id",
                JsonValue::from("r2-00000000000000000000000000000000"),
            ),
            ("skipped", JsonValue::Array(Vec::new())),
        ]);
        let manifest = JsonValue::Object(JsonObject::from([
            ("lane", JsonValue::from("files")),
            ("codec_version", JsonValue::Int(2)),
            ("payload", JsonValue::Object(payload)),
        ]));
        assert_eq!(
            Some(sha256_hex(&canonical_bytes(&manifest).unwrap()).as_str()),
            case.get("manifest").and_then(JsonValue::as_str),
            "{name}"
        );

        let list = List::take_from(&mut JsonObject::from([(key, top)])).unwrap();
        let deep = levels(&stored, &list) as i64;
        assert_eq!(case.get("levels"), Some(&JsonValue::Int(deep)), "{name}");
        assert_eq!(text(&stored.read(list).unwrap()), text(&files), "{name}");
    }
}

/// The worst names there can be, a cut before every one, on every level.
#[test]
fn no_list_the_writer_accepts_is_too_deep_to_read() {
    let most = |mut rows: usize| {
        let mut levels = 0;
        while rows > TOP_ROWS {
            rows = rows.div_ceil(MIN_PART);
            levels += 1;
        }
        levels
    };
    assert_eq!(most(MAX_ROWS), 19);
    assert!(most(MAX_ROWS) <= MAX_LEVELS);

    for count in [9, 16, 17, 1000, 5000] {
        let files = rows(count);
        let mut stored = Stored::default();
        let list = stored.write(&files, &|_, _| true);
        assert_eq!(levels(&stored, &list), most(count), "{count}");
        assert_eq!(text(&stored.read(list).unwrap()), text(&files));
    }
}

#[test]
fn names_that_never_cut_still_make_parts_that_can_be_read() {
    let files = rows(MAX_PART * 9 + 1);
    let mut stored = Stored::default();
    let list = stored.write(&files, &|_, _| false);
    for (_, bytes) in &stored.0 {
        match List::from_part(bytes).unwrap() {
            List::Files(rows) => assert!(rows.len() <= MAX_PART),
            List::Parts(parts) => assert!(parts.len() <= MAX_PART),
        }
    }
    assert_eq!(text(&stored.read(list).unwrap()), text(&files));
}

#[test]
fn an_edit_writes_one_part_on_each_level() {
    let mut files = rows(3000);
    let mut before = Stored::default();
    let list = before.write(&files, &hash_cuts);
    let deep = levels(&before, &list);
    let mut row = files[1700].clone().into_object().unwrap();
    row.set("hash", JsonValue::from("ab".repeat(32)));
    files[1700] = JsonValue::Object(row);
    let mut after = Stored::default();
    after.write(&files, &hash_cuts);
    let new = after
        .0
        .iter()
        .filter(|(hash, _)| before.get(hash).is_err())
        .count();
    assert_eq!(new, deep);
}

#[test]
fn the_writer_refuses_what_a_reader_would() {
    let write = |files: &[JsonValue]| {
        write_list(files, &mut |_| panic!("nothing may be stored"))
            .unwrap_err()
            .code
    };
    assert_eq!(write(&[row("b"), row("a")]), "files/bad-list");
    assert_eq!(write(&[row("a"), row("a")]), "files/bad-list");
    assert_eq!(write(&[JsonValue::Null]), "files/unknown-part");
}

fn chain(stored: &mut Stored, levels: usize) -> List {
    let mut hash = stored.put(&part_bytes(
        FILES,
        &[("a", canonicalize(&row("a")).unwrap())],
    ));
    for _ in 1..levels {
        let above = canonicalize(&parts_row("a", &hash)).unwrap();
        hash = stored.put(&part_bytes(PARTS, &[("a", above)]));
    }
    List::Parts(vec![PartRef {
        first: "a".to_string(),
        hash,
    }])
}

#[test]
fn the_level_limit_holds_exactly_also_for_a_part_known_from_another_list() {
    let mut stored = Stored::default();
    let deepest = chain(&mut stored, MAX_LEVELS);
    let List::Parts(top) = &deepest else {
        unreachable!()
    };
    let more = chain(&mut stored, MAX_LEVELS + 1);
    assert_eq!(stored.read(deepest.clone()).unwrap().len(), 1);
    assert_eq!(
        stored.read(more.clone()).unwrap_err().code,
        "files/bad-list"
    );

    let mut known = KnownParts::default();
    let mut walk = ListWalk::over_many(|hash: &ContentHash| stored.get(hash), &mut known);
    walk.walk(deepest.clone(), &mut Told::default()).unwrap();
    let List::Parts(more) = more else {
        unreachable!()
    };
    // `more` is one part above the chain that is known already.
    assert_ne!(more[0].hash, top[0].hash);
    let error = walk.walk(List::Parts(more), &mut Told::default());
    assert_eq!(error.unwrap_err().code, "files/bad-list");
}

#[test]
fn a_list_that_breaks_a_rule_is_refused() {
    let mut stored = Stored::default();
    let file = |path: &str| canonicalize(&row(path)).unwrap();
    let ab = stored.put_text(&format!(r#"{{"files":[{},{}]}}"#, file("a"), file("b")));
    let cz = stored.put_text(&format!(r#"{{"files":[{},{}]}}"#, file("c"), file("z")));
    let falling = stored.put_text(&format!(r#"{{"files":[{},{}]}}"#, file("b"), file("a")));
    let empty = stored.put_text(r#"{"files":[]}"#);
    let no_parts = stored.put_text(r#"{"parts":[]}"#);
    let part = |rows: &[(&str, &String)]| {
        let rows: Vec<String> = rows
            .iter()
            .map(|(first, hash)| format!(r#"{{"first":"{first}","hash":"{hash}"}}"#))
            .collect();
        parts(&format!(r#"{{"parts":[{}]}}"#, rows.join(",")))
    };
    assert_eq!(
        stored.read(part(&[("a", &ab), ("c", &cz)])).unwrap().len(),
        4
    );
    for (why, rows) in [
        ("the same part twice", vec![("a", &ab), ("a", &ab)]),
        ("parts out of order", vec![("c", &cz), ("a", &ab)]),
        ("another first path", vec![("0", &ab)]),
        ("rows past the next part", vec![("a", &ab), ("a0", &cz)]),
        ("reaches into the next part", vec![("c", &cz), ("d", &ab)]),
        ("rows out of order", vec![("b", &falling)]),
        ("an empty part", vec![("a", &empty)]),
        ("a part of no parts", vec![("a", &no_parts)]),
        ("no part at all", vec![]),
    ] {
        let error = stored.read(part(&rows)).unwrap_err();
        assert_eq!(error.code, "files/bad-list", "{why}");
        // The same where the parts are known from a good list.
        let mut known = KnownParts::default();
        let mut walk = ListWalk::over_many(|hash: &ContentHash| stored.get(hash), &mut known);
        walk.walk(part(&[("a", &ab), ("c", &cz)]), &mut Told::default())
            .unwrap();
        let error = walk.walk(part(&rows), &mut Told::default()).unwrap_err();
        assert_eq!(error.code, "files/bad-list", "known: {why}");
    }
}

#[test]
fn anything_codec_2_does_not_have_is_an_unknown_part() {
    let file = canonicalize(&row("a")).unwrap();
    for text in [
        "[]".to_string(),
        "{}".to_string(),
        r#"{"entries":[]}"#.to_string(),
        r#"{"files":{}}"#.to_string(),
        format!(r#"{{"files":[{file}],"parts":[]}}"#),
        format!(r#"{{"files":[{file}],"note":1}}"#),
        r#"{"files":[null]}"#.to_string(),
        r#"{"files":[{"kind":"file"}]}"#.to_string(),
        r#"{"files":[{"path":"a","kind":"file"}]}"#.to_string(),
        r#"{"files":[{"path":"a","kind":"file","hash":"x"}]}"#.to_string(),
        r#"{"files":[{"path":"a","kind":"link"}]}"#.to_string(),
        r#"{"files":[{"path":"a","kind":"fork"}]}"#.to_string(),
        r#"{"parts":[{"first":"a"}]}"#.to_string(),
    ] {
        let mut stored = Stored::default();
        let hash = stored.put(text.as_bytes());
        let first = "a".to_string();
        let error = stored.read(List::Parts(vec![PartRef { first, hash }]));
        assert_eq!(error.unwrap_err().code, "files/unknown-part", "{text}");
    }
}

#[test]
fn a_broken_part_is_named_with_its_files_and_the_rest_is_told() {
    let files = rows(900);
    let mut stored = Stored::default();
    let list = stored.write(&files, &hash_cuts);
    let List::Parts(top) = &list else {
        unreachable!()
    };
    let gone = top[1].clone();
    let end = top[2].first.clone();
    stored.0.retain(|(hash, _)| *hash != gone.hash);

    assert_eq!(
        stored.read(list.clone()).unwrap_err().code,
        "cas/missing-object"
    );
    let mut told = Told {
        go_on: true,
        ..Told::default()
    };
    ListWalk::new(|hash: &ContentHash| stored.get(hash))
        .walk(list, &mut told)
        .unwrap();
    let covers = format!(
        "the files from {:?} up to, not including, {end:?}",
        gone.first
    );
    assert_eq!(told.broken, [(covers, "cas/missing-object")]);
    let left: Vec<_> = files
        .iter()
        .filter(|row| {
            let path = row_path(row).unwrap();
            path < gone.first.as_str() || path >= end.as_str()
        })
        .cloned()
        .collect();
    assert_eq!(text(&told.files), text(&left));
}

#[test]
fn a_walk_over_many_lists_reads_a_shared_part_once() {
    let mut files = rows(500);
    let mut stored = Stored::default();
    let one = stored.write(&files, &hash_cuts);
    files.push(row("g"));
    let two = stored.write(&files, &hash_cuts);
    let mut known = KnownParts::default();
    let mut walk = ListWalk::over_many(|hash: &ContentHash| stored.get(hash), &mut known);
    let mut first = Told::default();
    walk.walk(one.clone(), &mut first).unwrap();
    let mut second = Told::default();
    walk.walk(two, &mut second).unwrap();
    assert!(
        second.entered <= 4 && second.again > 4,
        "{}",
        second.entered
    );
    let mut third = Told::default();
    walk.walk(one, &mut third).unwrap();
    assert_eq!((third.entered, third.files.len()), (0, 0));
}
