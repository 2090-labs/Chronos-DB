//! `chronos import <folder> <table> data.csv --schema schema.csv`: a copy of one Postgres table.
//!
//! Made on the Postgres side with:
//!   psql -c "\copy <table> to 'data.csv' csv header"
//!   psql --csv -t -c "<SCHEMA_QUERY, with the table's name for {table}>" > schema.csv
//! schema.csv has one row per column: name, data_type, is_nullable (YES/NO), in the primary key (t/f).
//!
//!   schema.csv ─> columns ─> no primary key? ─> refuse
//!                         ─> CREATE TABLE ... (inside BEGIN, so a failure leaves no table)
//!   data.csv ──> RFC 4180 records ─> header must name the schema's columns
//!            ──> each field: empty = NULL, "" = empty text, else coerced to its column's type
//!                bad row or value ─> ROLLBACK, error naming line and column
//!            ──> INSERT per row ─> COMMIT ─> "imported N rows"
//!
//! `--mask email=hash[,col=mode]`: those columns' values are replaced before they are stored (see
//! `chronos::sql::ImportMask`), so the folder never holds them.

use chronos::Db;
use chronos::sql::{ImportMask, Session, Type, Value, coerce};

/// The query that makes schema.csv, with the table's name in place of `{table}` (docs/sql.md).
pub const SCHEMA_QUERY: &str = "select c.column_name, c.data_type, c.is_nullable, \
exists (select 1 from information_schema.table_constraints tc \
join information_schema.key_column_usage k using (constraint_schema, constraint_name) \
where tc.table_name = c.table_name and tc.table_schema = c.table_schema \
and tc.constraint_type = 'PRIMARY KEY' and k.column_name = c.column_name) \
from information_schema.columns c where c.table_name = '{table}' and c.table_schema = current_schema() order by c.ordinal_position";

/// How to use `chronos import`, with the two psql commands that make its files.
pub fn help() -> String {
    format!(
        "usage: chronos import <folder> <table> <data.csv> --schema <schema.csv> [--mask col=hash|format|partial|null,...]\n   \
         or: chronos import <folder> postgres://user:password@host:port/database [--dry-run] [--mask table.col=hash,...] (a whole database)\n\n\
         --mask replaces a column's values before they are stored, so the folder never holds them: hash (a keyed hash,\n\
         equal values alike, so joins still match), format (same shape), partial (last four characters) or null.\n\
         Keyed by CHRONOS_MASK_KEY (64 hex digits) if set, else by the database's own mask key.\n\n\
         Make the two files from Postgres (put your table's name in place of TABLE):\n  \
         psql -c \"\\copy TABLE to 'data.csv' csv header\"\n  \
         psql --csv -t -c \"{}\" > schema.csv",
        SCHEMA_QUERY.replace("{table}", "TABLE")
    )
}

#[derive(Debug)]
struct Column {
    name: String,
    ty: Type,
    not_null: bool,
    key: bool,
}

/// Imports `data` into a new table `table` on `branch`. Returns what to print (the row count,
/// and a warning per column imported as text), or an error naming the file, line and column.
pub fn run(db: &Db, branch: &str, table: &str, data: &str, schema: &str, mask: Option<&str>) -> Result<String, String> {
    let read = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"));
    let (cols, mut warnings) = columns(&read(schema)?).map_err(|e| format!("{schema}: {e}"))?;
    let masks = match mask {
        Some(spec) => chronos::sql::import_masks(db, spec)?,
        None => vec![],
    };
    let masked = masked_columns(&cols, table, &masks)?;
    let text = read(data)?;

    let mut s = Session::new(branch);
    let mut sql = |q: &str, params: &[Value]| s.run(db, q, params).map(|_| ()).map_err(|e| e.described());
    if chronos::sql::tables(db, branch).map_err(|e| e.message)?.iter().any(|t| t.name == table) {
        return Err(format!("table \"{table}\" already exists on {branch}; import into a new table name"));
    }
    let mut defs: Vec<String> = cols
        .iter()
        .map(|c| {
            let mut d = format!("{} {}", ident(&c.name), c.ty.name());
            if c.not_null {
                d += " not null";
            }
            d
        })
        .collect();
    let key: Vec<String> = cols.iter().filter(|c| c.key).map(|c| ident(&c.name)).collect();
    defs.push(format!("primary key ({})", key.join(", ")));
    sql("begin", &[])?;
    let loaded = (|| {
        sql(&format!("create table {} ({})", ident(table), defs.join(", ")), &[])?;
        load(&text, &cols, &masked, table, &mut sql).map_err(|e| format!("{data}: {e}"))
    })();
    let n = match loaded {
        Ok(n) => n,
        Err(e) => {
            let _ = sql("rollback", &[]);
            return Err(e);
        }
    };
    sql("commit", &[])?;
    for (i, m) in masked.iter().enumerate() {
        if let Some(m) = m {
            warnings.push(format!("column {} masked at import ({}): its values aren't stored", cols[i].name, m.mode()));
        }
    }
    let mut out = warnings;
    out.push(format!("imported {n} row{} into {table}", if n == 1 { "" } else { "s" }));
    Ok(out.join("\n"))
}

/// Each column's mask (by `cols`' order), checked: a rule names a column of this table, a mask other than NULL goes
/// into a text column only (see `ImportMask::needs_text`), and NULL not into a NOT NULL or key column.
fn masked_columns(cols: &[Column], table: &str, masks: &[ImportMask]) -> Result<Vec<Option<ImportMask>>, String> {
    let mut out = vec![None; cols.len()];
    for m in masks {
        if m.table.as_deref().is_some_and(|t| t != table) {
            return Err(format!(
                "--mask {}.{}: this import is of table {table}",
                m.table.as_deref().unwrap_or(""),
                m.column
            ));
        }
        let Some(i) = cols.iter().position(|c| c.name == m.column) else {
            return Err(format!("--mask {}: the schema has no column {}", m.column, m.column));
        };
        let c = &cols[i];
        if m.needs_text() && c.ty != Type::Text {
            return Err(format!(
                "--mask {}={}: column {} is {}, and a masked value is text; mask it with null, or import it as text",
                c.name,
                m.mode(),
                c.name,
                c.ty.name()
            ));
        }
        if !m.needs_text() && (c.not_null || c.key) {
            return Err(format!("--mask {}=null: column {} is NOT NULL", c.name, c.name));
        }
        out[i] = Some(m.clone());
    }
    Ok(out)
}

/// Inserts every record after the header. Returns the row count.
// ponytail: one INSERT per row, parsed each time (~seconds per million rows); batch rows per
// statement if big imports get slow. The whole import is one transaction held in memory.
fn load(
    text: &str,
    cols: &[Column],
    masked: &[Option<ImportMask>],
    table: &str,
    sql: &mut impl FnMut(&str, &[Value]) -> Result<(), String>,
) -> Result<usize, String> {
    let mut records = Records::new(text);
    let Some((_, header)) = records.next().transpose()? else { return Err("empty file: expected a header row".into()) };
    let header: Vec<String> = header.into_iter().map(Option::unwrap_or_default).collect();
    let order: Vec<(&Column, Option<&ImportMask>)> = header
        .iter()
        .map(|h| {
            let i = cols
                .iter()
                .position(|c| c.name == *h)
                .ok_or_else(|| format!("line 1: column \"{h}\" isn't in the schema"))?;
            Ok::<_, String>((&cols[i], masked.get(i).and_then(Option::as_ref)))
        })
        .collect::<Result<_, _>>()?;
    if let Some(c) = cols.iter().find(|c| !header.contains(&c.name)) {
        return Err(format!("line 1: the header has no column \"{}\"", c.name));
    }
    let names: Vec<String> = order.iter().map(|(c, _)| ident(&c.name)).collect();
    let marks: Vec<String> = (1..=order.len()).map(|i| format!("${i}")).collect();
    let insert = format!("insert into {} ({}) values ({})", ident(table), names.join(", "), marks.join(", "));

    let mut n = 0;
    for rec in records {
        let (line, fields) = rec?;
        if fields.len() != order.len() {
            return Err(format!("line {line}: {} fields, but the header has {}", fields.len(), order.len()));
        }
        let mut params = Vec::with_capacity(fields.len());
        for (f, (c, mask)) in fields.into_iter().zip(&order) {
            // (masked before it's coerced or stored: the value itself goes no further than here)
            let f = match mask {
                Some(m) => f.and_then(|s| m.apply(&s)),
                None => f,
            };
            let v = match f {
                None if c.not_null || c.key => {
                    return Err(format!("line {line}, column {}: empty, but the column is NOT NULL", c.name));
                }
                None => Value::Null,
                Some(s) => coerce(Value::Text(s), c.ty)
                    .map_err(|e| format!("line {line}, column {}: {}", c.name, e.message))?,
            };
            params.push(v);
        }
        sql(&insert, &params).map_err(|e| format!("line {line}: {e}"))?;
        n += 1;
    }
    Ok(n)
}

/// Reads schema.csv. Returns the columns and a warning per column whose type becomes text.
fn columns(text: &str) -> Result<(Vec<Column>, Vec<String>), String> {
    let (mut cols, mut warnings) = (vec![], vec![]);
    for rec in Records::new(text) {
        let (line, f) = rec?;
        let f: Vec<String> = f.into_iter().map(Option::unwrap_or_default).collect();
        let [name, pg, nullable, key] = &f[..] else {
            return Err(format!("line {line}: expected 4 fields (name, type, nullable, key), got {}", f.len()));
        };
        let ty = pg_type(pg).unwrap_or_else(|| {
            warnings.push(format!("warning: column {name} has type {pg}, imported as text"));
            Type::Text
        });
        let key = matches!(key.as_str(), "t" | "true");
        cols.push(Column { name: name.clone(), ty, not_null: nullable == "NO", key });
    }
    match cols.iter().filter(|c| c.key).count() {
        _ if cols.is_empty() => {
            Err("no columns: is the table name in the query right, and is the table in your current schema?".into())
        }
        0 => Err("the table has no primary key; Chronos keys every row by one".into()),
        _ => Ok((cols, warnings)),
    }
}

/// Postgres's `information_schema` data_type, as a Chronos type; None for types kept as text.
fn pg_type(t: &str) -> Option<Type> {
    Some(match t {
        "smallint" => Type::SmallInt,
        "integer" => Type::Int,
        "bigint" => Type::BigInt,
        "real" | "double precision" => Type::Float,
        "numeric" => Type::Numeric,
        "text" | "character varying" | "character" => Type::Text,
        "uuid" => Type::Uuid,
        "inet" => Type::Inet,
        "cidr" => Type::Cidr,
        "macaddr" => Type::MacAddr,
        "macaddr8" => Type::MacAddr8,
        "boolean" => Type::Bool,
        "json" => Type::JsonText,
        "jsonb" => Type::Json,
        "date" => Type::Date,
        "timestamp without time zone" => Type::Timestamp,
        "timestamp with time zone" => Type::TimestampTz,
        "interval" => Type::Interval,
        "time without time zone" => Type::Time,
        _ => return None,
    })
}

/// A name as a quoted SQL identifier.
fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// RFC 4180 records: (line the record starts on, fields). A field is None when empty and
/// unquoted (how `\copy ... csv` writes NULL), and Some("") when quoted empty.
struct Records<'a> {
    s: &'a [u8],
    i: usize,
    line: usize,
}

impl<'a> Records<'a> {
    fn new(s: &'a str) -> Records<'a> {
        Records { s: s.strip_prefix('\u{feff}').unwrap_or(s).as_bytes(), i: 0, line: 1 }
    }
}

impl Iterator for Records<'_> {
    type Item = Result<(usize, Vec<Option<String>>), String>;

    fn next(&mut self) -> Option<Self::Item> {
        let (s, start) = (self.s, self.line);
        if self.i >= s.len() {
            return None;
        }
        let (mut fields, mut field, mut quoted) = (vec![], Vec::new(), false);
        loop {
            match s.get(self.i) {
                Some(b'"') if field.is_empty() && !quoted => {
                    quoted = true;
                    self.i += 1;
                    loop {
                        match s.get(self.i) {
                            None => return Some(Err(format!("line {start}: a quoted field never ends"))),
                            Some(b'"') if s.get(self.i + 1) == Some(&b'"') => {
                                field.push(b'"');
                                self.i += 2;
                            }
                            Some(b'"') => {
                                self.i += 1;
                                break;
                            }
                            Some(&c) => {
                                self.line += (c == b'\n') as usize;
                                field.push(c);
                                self.i += 1;
                            }
                        }
                    }
                    if !matches!(s.get(self.i), None | Some(b',' | b'\n' | b'\r')) {
                        return Some(Err(format!("line {}: text after a closing quote", self.line)));
                    }
                }
                Some(b',') => {
                    fields.push(take(&mut field, quoted));
                    quoted = false;
                    self.i += 1;
                }
                None | Some(b'\n' | b'\r') => {
                    fields.push(take(&mut field, quoted));
                    if s.get(self.i) == Some(&b'\r') {
                        self.i += 1;
                    }
                    if s.get(self.i) == Some(&b'\n') {
                        self.i += 1;
                    }
                    self.line += 1;
                    return Some(Ok((start, fields)));
                }
                Some(&c) => {
                    field.push(c);
                    self.i += 1;
                }
            }
        }
    }
}

fn take(field: &mut Vec<u8>, quoted: bool) -> Option<String> {
    let f = std::mem::take(field);
    (quoted || !f.is_empty()).then(|| String::from_utf8_lossy(&f).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(s: &str) -> Vec<(usize, Vec<Option<String>>)> {
        Records::new(s).collect::<Result<_, _>>().unwrap()
    }

    #[test]
    fn csv_records() {
        let some = |s: &str| Some(s.to_string());
        let r = all("id,note\n1,\"a, \"\"b\"\"\"\n2,\n3,\"\"\n4,\"two\r\nlines\"\r\n5,x");
        assert_eq!(r[1], (2, vec![some("1"), some("a, \"b\"")]));
        assert_eq!(r[2], (3, vec![some("2"), None]), "empty unquoted is NULL");
        assert_eq!(r[3], (4, vec![some("3"), some("")]), "quoted empty is empty text");
        assert_eq!(r[4], (5, vec![some("4"), some("two\r\nlines")]));
        assert_eq!(r[5], (7, vec![some("5"), some("x")]), "line numbers count newlines inside quotes");
        assert!(Records::new("a,\"b").next().unwrap().is_err());
        assert!(Records::new("a,\"b\"c").next().unwrap().is_err());
    }

    #[test]
    fn schema_rules() {
        let (cols, warn) = columns("id,integer,NO,t\nname,text,YES,f\ntags,ARRAY,YES,f\n").unwrap();
        assert_eq!(cols.len(), 3);
        assert!(cols[0].key && cols[2].ty == Type::Text);
        assert_eq!(warn, ["warning: column tags has type ARRAY, imported as text"]);
        assert!(columns("id,integer,NO,f\n").unwrap_err().contains("no primary key"));
        assert_eq!(columns("a,integer,NO,t\nb,integer,NO,t\n").unwrap().0.len(), 2, "a key of several columns");
        assert!(columns("a,integer\n").unwrap_err().contains("expected 4 fields"));
        let (cols, warn) = columns("id,integer,NO,t\nprice,numeric,YES,f\n").unwrap();
        assert!(cols[1].ty == Type::Numeric && warn.is_empty(), "numeric stays exact: {warn:?}");
    }

    /// `--mask`: the folder holds no plaintext of a masked column (CHRONOS_KEY unset, so the files aren't
    /// encrypted and a value would show), hashed values equal across two tables so they still join, PARTIAL and
    /// NULL; a rule for a missing column, or a hash into a number column, is refused before anything is made.
    #[test]
    fn masked_columns_never_reach_the_folder() {
        if std::env::var_os("CHRONOS_KEY").is_some() || std::env::var_os("CHRONOS_MASK_KEY").is_some() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("chronos-import-mask-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, text: &str| {
            let p = dir.join(name);
            std::fs::write(&p, text).unwrap();
            p.display().to_string()
        };
        let schema = file("schema.csv", "id,integer,NO,t\nemail,text,YES,f\nphone,text,YES,f\nnote,text,YES,f\n");
        let people = file(
            "people.csv",
            "id,email,phone,note\n1,ann.secret@example.com,555-0199,keep out\n2,bob.secret@example.com,555-0142,x\n",
        );
        let leads_schema = file("lschema.csv", "id,integer,NO,t\nemail,text,YES,f\n");
        let leads = file("leads.csv", "id,email\n10,bob.secret@example.com\n");
        let folder = dir.join("db");
        let db = Db::open(&folder).unwrap();
        let out = run(&db, "main", "people", &people, &schema, Some("email=hash,phone=partial,note=null")).unwrap();
        assert!(out.contains("column email masked at import (hash)"), "{out}");
        run(&db, "main", "leads", &leads, &leads_schema, Some("leads.email=hash")).unwrap();
        let q = |sql: &str| -> Vec<Vec<String>> {
            let out = chronos::sql::run(&db, "main", sql, &[]).unwrap();
            out.last().unwrap().rows.iter().map(|r| r.iter().map(|v| v.to_text()).collect()).collect()
        };
        let r = q("select email, phone, note from people order by id");
        assert!(r[0][0].starts_with("m_"), "{r:?}");
        assert_eq!((r[0][1].as_str(), r[0][2].as_str()), ("****0199", ""));
        assert_eq!(q("select p.id from people p join leads l on l.email = p.email"), [["2"]], "the hashes join");
        // refused before a table is made
        let e = run(&db, "main", "other", &people, &schema, Some("mail=hash")).unwrap_err();
        assert!(e.contains("no column mail"), "{e}");
        let e = run(&db, "main", "other", &people, &schema, Some("id=hash")).unwrap_err();
        assert!(e.contains("a masked value is text"), "{e}");
        let e = run(&db, "main", "other", &people, &schema, Some("people.email=hash")).unwrap_err();
        assert!(e.contains("this import is of table other"), "{e}");
        assert!(chronos::sql::tables(&db, "main").unwrap().iter().all(|t| t.name != "other"));
        drop(db);
        // no file of the folder holds a masked value as it was
        fn files(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() { files(&p, out) } else { out.push(p) }
            }
        }
        let mut all = vec![];
        files(&folder, &mut all);
        assert!(!all.is_empty());
        for p in all {
            let bytes = std::fs::read(&p).unwrap();
            for secret in ["ann.secret", "bob.secret", "555-0142", "keep out"] {
                assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()), "{secret} in {}", p.display());
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
