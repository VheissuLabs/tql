use std::path::PathBuf;

use app::database;
use app::driver::Driver;
use app::settings::{self, Settings};
use app::store::Connection;
use app::terminal::Fake;
use app::tui::Browser;

const SAVE: &str = "\x13";
const DOWN: &str = "\x1b[B";

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Scratch {
        let path =
            std::env::temp_dir().join(format!("tql-enums-{}-{label}.duckdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        duckdb::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "create type mood as enum ('sad', 'ok', 'happy');
                 create table people (
                     id integer primary key,
                     name varchar,
                     feeling mood,
                     size enum ('small', 'large') not null default 'small'
                 );
                 insert into people values (1, 'Ada', 'ok', 'small'), (2, 'Grace', null, 'large');",
            )
            .unwrap();
        Scratch { path }
    }

    fn open(&self, vim: bool) -> Fake<Browser> {
        let mut configured = Settings::default();
        configured.sql_vim = vim;
        settings::install(configured);
        let connection = Connection {
            driver: Driver::Duckdb,
            database: Some(self.path.display().to_string()),
            ..Connection::sqlite("duck", "")
        };
        let database = database::connect(&connection, None).unwrap();
        let mut fake = Fake::sized(Browser::new(connection, database).unwrap(), 100, 30);
        fake.press("\t");
        fake
    }

    fn first(&self, column: &str) -> Option<String> {
        duckdb::Connection::open(&self.path)
            .unwrap()
            .query_row(
                &format!("select {column}::varchar from people where id = 1"),
                [],
                |row| row.get(0),
            )
            .unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("duckdb.wal"));
    }
}

#[test]
fn editing_an_enum_cell_picks_from_its_values() {
    let scratch = Scratch::new("cell");
    let mut fake = scratch.open(false);

    fake.press("lle");
    assert!(fake.app.edits.editing().is_none());
    let screen = fake.screen();
    assert!(screen.contains("feeling  ·  one of"), "{screen}");
    assert!(screen.contains("happy"), "{screen}");

    fake.press(DOWN);
    fake.press("\n:w\n");
    assert_eq!(scratch.first("feeling").as_deref(), Some("happy"));
}

#[test]
fn typing_narrows_the_values_before_picking() {
    let scratch = Scratch::new("filter");
    let mut fake = scratch.open(false);

    fake.press("llesa\n:w\n");
    assert_eq!(scratch.first("feeling").as_deref(), Some("sad"));
}

#[test]
fn a_column_that_is_not_an_enum_still_opens_the_text_editor() {
    let scratch = Scratch::new("text");
    let mut fake = scratch.open(false);

    fake.press("le");
    assert_eq!(fake.app.edits.editing().as_deref(), Some("Ada"));
}

#[test]
fn the_record_form_picks_with_j_and_k_in_vim_mode() {
    let scratch = Scratch::new("form");
    let mut fake = scratch.open(true);

    fake.press("Ejj\n");
    let screen = fake.screen();
    assert!(screen.contains("j/k move"), "{screen}");

    fake.press("jj\n");
    let form = fake.app.edits.form().unwrap();
    assert_eq!(form.value("feeling"), None);
    assert_eq!(form.current().name, "size");

    fake.press(&format!("\nj\n{SAVE}:w\n"));
    assert_eq!(scratch.first("feeling"), None);
    assert_eq!(scratch.first("size").as_deref(), Some("large"));
}

#[test]
fn escape_leaves_the_value_alone() {
    let scratch = Scratch::new("escape");
    let mut fake = scratch.open(false);

    fake.press("lle\x1b");
    assert!(!fake.app.edits.pending());
    assert!(!fake.screen().contains("one of"));
}
