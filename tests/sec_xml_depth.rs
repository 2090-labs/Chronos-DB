//! XML and XPath that nest too deep are refused, not read until the thread's stack runs out (which aborts the whole
//! process): elements past libxml's 256 levels, XPath expressions past 1000 (the 2026-11-30 review, H1 and H2).

use chronos::sql::{Session, SqlError};
use chronos::{Db, MAIN};

/// The one value `sql` gives.
fn one(db: &Db, s: &mut Session, sql: &str) -> String {
    let out = s.run(db, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap();
    out.rows[0][0].to_text()
}

/// The error `sql` is refused with.
fn refused(db: &Db, s: &mut Session, sql: &str) -> SqlError {
    match s.run(db, sql, &[]) {
        Ok(_) => panic!("{sql}: ran, and should have been refused"),
        Err(e) => e,
    }
}

fn detail(e: &SqlError) -> String {
    e.info.as_ref().and_then(|i| i.detail.clone()).unwrap_or_default()
}

/// `n` elements, each inside the one before.
fn nested(n: usize) -> String {
    format!("(repeat('<a>', {n}) || repeat('</a>', {n}))")
}

#[test]
fn xml_nested_past_256_levels_is_refused() {
    let (db, mut s) = (Db::new(), Session::new(MAIN));
    for n in [300, 100_000] {
        let sql = format!("select {}::xml", nested(n));
        let e = refused(&db, &mut s, &sql);
        assert_eq!(e.code, "2200N", "{n}: {e}");
        assert!(detail(&e).contains("Excessive depth in document: 256"), "{n}: {}", detail(&e));
    }
    // 200 levels are read as before
    let sql = format!("select length({}::xml::text)", nested(200));
    assert_eq!(one(&db, &mut s, &sql), (200 * 7).to_string());
}

#[test]
fn xpath_nested_too_deep_is_refused() {
    let (db, mut s) = (Db::new(), Session::new(MAIN));
    for path in [
        "repeat('(', 100000) || '1' || repeat(')', 100000)",
        "repeat('-', 100000) || '1'",
        "repeat('not(', 100000) || '1' || repeat(')', 100000)",
    ] {
        for f in ["xpath", "xpath_exists"] {
            let sql = format!("select {f}({path}, '<a/>'::xml)");
            let e = refused(&db, &mut s, &sql);
            assert_eq!(e.code, "XX000", "{sql}: {e}");
            assert!(detail(&e).contains("too complex"), "{sql}: {}", detail(&e));
        }
    }
    // modest nesting still evaluates: signs cancel in pairs
    assert_eq!(one(&db, &mut s, "select xpath('((-(-1)))', '<a/>'::xml)"), "{1}");
    assert_eq!(one(&db, &mut s, "select xpath('-(-(-2))', '<a/>'::xml)"), "{-2}");
    let sql = format!("select xpath({} || '1' || {}, '<a/>'::xml)", "repeat('(', 50)", "repeat(')', 50)");
    assert_eq!(one(&db, &mut s, &sql), "{1}");
}

#[test]
fn xpath_over_a_document_nested_too_deep_is_refused() {
    let (db, mut s) = (Db::new(), Session::new(MAIN));
    for f in ["xpath", "xpath_exists"] {
        let sql = format!("select {f}('//a', {}::xml)", nested(300));
        let e = refused(&db, &mut s, &sql);
        assert!(matches!(e.code, "2200N" | "2200M"), "{sql}: {e}");
        assert!(detail(&e).contains("Excessive depth in document"), "{sql}: {}", detail(&e));
    }
    // 200 levels: every element is found
    let sql = format!("select array_length(xpath('//a', {}::xml), 1)", nested(200));
    assert_eq!(one(&db, &mut s, &sql), "200");
}
