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

    /// Walk `list`, going on behind what is broken.
    fn tell(&self, list: List, known: &mut KnownParts, told: &mut Told) {
        told.go_on = true;
        ListWalk::new(|hash: &ContentHash| self.get(hash), known)
            .walk(list, told)
            .unwrap();
    }

    fn read(&self, list: List) -> Result<Vec<JsonValue>, CheckpointError> {
        let mut told = Told::default();
        ListWalk::new(
            |hash: &ContentHash| self.get(hash),
            &mut KnownParts::default(),
        )
        .walk(list, &mut told)?;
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
    fn again(&mut self, _: &PartRef, covers: &Covers, sound: bool) -> Result<(), CheckpointError> {
        self.again += 1;
        if !sound {
            self.broken.push((covers.to_string(), "as before"));
        }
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

fn parts(text: &str) -> Result<List, CheckpointError> {
    List::take_from(&mut parse_json(text).unwrap().into_object().unwrap())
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

fn put_files(stored: &mut Stored, paths: &[&str]) -> ContentHash {
    let rows: Vec<_> = paths
        .iter()
        .map(|path| (*path, Cow::Owned(row(path))))
        .collect();
    stored.put(&part_bytes(FILES, &rows).unwrap())
}

fn put_parts(stored: &mut Stored, rows: &[(&str, &ContentHash)]) -> ContentHash {
    let rows: Vec<_> = rows
        .iter()
        .map(|(first, hash)| (*first, Cow::Owned(parts_row(first, hash))))
        .collect();
    stored.put(&part_bytes(PARTS, &rows).unwrap())
}

fn top(rows: &[(&str, &ContentHash)]) -> List {
    let part = |(first, hash): &(&str, &ContentHash)| PartRef {
        first: first.to_string(),
        hash: (*hash).clone(),
    };
    List::Parts(rows.iter().map(part).collect())
}

fn chain(stored: &mut Stored, levels: usize) -> List {
    let mut hash = put_files(stored, &["a"]);
    for _ in 1..levels {
        hash = put_parts(stored, &[("a", &hash)]);
    }
    top(&[("a", &hash)])
}

fn told_paths(told: &Told) -> Vec<&str> {
    told.files
        .iter()
        .map(|row| row_path(row).unwrap())
        .collect()
}

/// What one list has wrong about a part is no fact about the part: a list
/// that has it right is told in full, whichever is walked first.
#[test]
fn a_part_out_of_its_place_in_one_list_is_told_in_the_next() {
    let mut stored = Stored::default();
    let gone = ContentHash::new("0".repeat(64)).unwrap();
    let ab = put_files(&mut stored, &["a", "b"]);
    let cd = put_files(&mut stored, &["c", "d"]);
    let low = put_parts(&mut stored, &[("a", &ab), ("c", &cd)]);
    let deep = put_parts(&mut stored, &[("a", &low)]);
    let good = [("a", &deep)];
    let mut deepest = deep.clone();
    for _ in 0..MAX_LEVELS {
        deepest = put_parts(&mut stored, &[("a", &deepest)]);
    }
    for (why, bad) in [
        ("first", vec![("0", &deep)]),
        ("until", vec![("a", &deep), ("b", &gone)]),
        ("until, further down", vec![("a", &deep), ("cc", &gone)]),
        ("level", vec![("a", &deepest)]),
    ] {
        let mut known = KnownParts::default();
        let mut first = Told::default();
        stored.tell(top(&bad), &mut known, &mut first);
        assert_eq!(first.broken[0].1, "files/bad-list", "{why}");
        let mut told = Told::default();
        stored.tell(top(&good), &mut known, &mut told);
        assert_eq!(told.broken, [], "{why}");
        // Each file of the good list was told, now or before.
        let all = [told_paths(&first), told_paths(&told)].concat();
        for path in ["a", "b", "c", "d"] {
            assert!(all.contains(&path), "{why}: {path} was never told");
        }
    }

    // What is broken in itself is so for every list, and is said for each.
    let broken = put_parts(&mut stored, &[("a", &ab), ("c", &gone)]);
    let mut known = KnownParts::default();
    for code in ["cas/missing-object", "as before"] {
        let mut told = Told::default();
        stored.tell(top(&[("a", &broken)]), &mut known, &mut told);
        assert_eq!(told.broken.len(), 1);
        assert_eq!(told.broken[0].1, code);
    }
}

/// Twice the same part on each level: 2^22 ways to its files, and one right one.
#[test]
fn a_part_named_twice_on_every_level_is_entered_once() {
    let mut stored = Stored::default();
    let gone = ContentHash::new("0".repeat(64)).unwrap();
    let mut hash = put_files(&mut stored, &["a", "b"]);
    for level in 1..MAX_LEVELS - 1 {
        hash = put_parts(
            &mut stored,
            &[("a", &hash), (&format!("c{level:02}"), &hash)],
        );
    }
    for list in [top(&[("a", &hash)]), top(&[("a", &hash), ("d", &gone)])] {
        let mut told = Told::default();
        stored.tell(list, &mut KnownParts::default(), &mut told);
        assert_eq!(told_paths(&told), ["a", "b"]);
        assert!(told.entered <= MAX_LEVELS, "{}", told.entered);
        assert!(told.broken.len() <= MAX_LEVELS, "{}", told.broken.len());
    }
}

#[test]
fn nothing_is_told_from_outside_the_place_of_its_part() {
    let mut stored = Stored::default();
    let gone = ContentHash::new("0".repeat(64)).unwrap();
    let ax = put_files(&mut stored, &["a", "x"]);
    let above = put_parts(&mut stored, &[("a", &ax)]);
    for (bad, left) in [
        (vec![("a", &ax), ("m", &gone), ("y", &ax)], vec![]),
        (vec![("a", &above), ("m", &gone)], vec![]),
        (vec![("0", &ax), ("m", &gone)], vec![]),
        (vec![("a", &above), ("y", &gone)], vec!["a", "x"]),
    ] {
        let mut told = Told::default();
        stored.tell(top(&bad), &mut KnownParts::default(), &mut told);
        assert_eq!(told_paths(&told), left);
        assert_eq!(told.broken.len(), bad.len() - usize::from(!left.is_empty()));
    }
}

#[test]
fn the_row_limit_counts_behind_a_broken_part_and_in_known_ones() {
    let mut stored = Stored::default();
    let gone = ContentHash::new("0".repeat(64)).unwrap();
    let ab = put_files(&mut stored, &["a", "b"]);
    let cd = put_files(&mut stored, &["c", "d"]);
    let ef = put_files(&mut stored, &["e", "f"]);
    let list = top(&[("a", &ab), ("bb", &gone), ("c", &cd), ("e", &ef)]);
    let mut known = KnownParts::default();
    for run in ["new", "known"] {
        for (max_rows, holds) in [(6, true), (5, false)] {
            let mut told = Told {
                go_on: true,
                ..Told::default()
            };
            let mut walk = ListWalk::new(|hash: &ContentHash| stored.get(hash), &mut known);
            walk.max_rows = max_rows;
            let walked = walk.walk(list.clone(), &mut told);
            assert!(told.files.len() <= max_rows);
            assert_eq!(walked.is_ok(), holds, "{run} {max_rows}");
            if let Err(error) = walked {
                assert_eq!(error.code, "files/bad-list");
            }
        }
    }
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
    let mut walk = ListWalk::new(|hash: &ContentHash| stored.get(hash), &mut known);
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
    fn code<T>(read: Result<T, CheckpointError>) -> &'static str {
        read.map(drop).unwrap_err().code
    }
    assert_eq!(
        stored
            .read(part(&[("a", &ab), ("c", &cz)]).unwrap())
            .unwrap()
            .len(),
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
        let list = part(&rows);
        let read = |list: List| stored.read(list);
        assert_eq!(code(list.and_then(read)), "files/bad-list", "{why}");
        // The same where the parts are known from a good list.
        let mut known = KnownParts::default();
        let mut walk = ListWalk::new(|hash: &ContentHash| stored.get(hash), &mut known);
        walk.walk(
            part(&[("a", &ab), ("c", &cz)]).unwrap(),
            &mut Told::default(),
        )
        .unwrap();
        let walked = part(&rows).and_then(|list| walk.walk(list, &mut Told::default()));
        assert_eq!(code(walked), "files/bad-list", "known: {why}");
    }
}

#[test]
fn anything_codec_2_does_not_have_is_an_unknown_part() {
    let file = canonicalize(&row("a")).unwrap();
    for text in [
        "[]".to_string(),
        "{}".to_string(),
        r#"{"entries":[]}"#.to_string(),
        r#"{"entries":[],"files":[]}"#.to_string(),
        format!(
            r#"{{"parts":[{{"first":"a","hash":"{0}","more":1}}]}}"#,
            "0".repeat(64)
        ),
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
    let mut told = Told::default();
    stored.tell(list, &mut KnownParts::default(), &mut told);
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
    let mut walk = ListWalk::new(|hash: &ContentHash| stored.get(hash), &mut known);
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
