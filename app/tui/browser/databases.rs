use super::*;
use crate::driver::Driver;
use crate::tui::history::{self, Execution};

const SYSTEM_DATABASES: [&str; 8] = [
    "information_schema",
    "mysql",
    "performance_schema",
    "sys",
    "master",
    "model",
    "msdb",
    "tempdb",
];

const REFUSED: &str = "THE DATABASE SAID NO";

fn database_name(typed: &str) -> String {
    typed
        .trim_matches([' ', '\t', '`', '"', '\'', '[', ']'])
        .to_string()
}

impl Browser {
    pub(super) fn open_databases(&mut self) {
        if let Some(why) = one_database(self.connection.driver) {
            self.say(why);
            return;
        }
        let databases = self.database.databases().unwrap_or_default();
        if databases.is_empty() {
            self.say("no databases to switch to");
            return;
        }
        let chosen = self.active_database.clone().unwrap_or_default();
        self.databases = Some(Choice::new(
            "DATABASE",
            databases,
            &chosen,
            !self.connection.read_only,
        ));
    }

    pub(super) fn type_into_databases(&mut self, key: Key) {
        let Some(choice) = self.databases.as_mut() else {
            return;
        };
        if let Some(index) = choice.review_index {
            match key {
                Key::Escape => choice.review_index = None,
                Key::Up | Key::Ctrl('p') => choice.review_index = Some(index.saturating_sub(1)),
                Key::Down | Key::Ctrl('n') => {
                    choice.review_index = Some((index + 1).min(choice.marked.len() - 1))
                }
                Key::Enter => {
                    let names = std::mem::take(&mut choice.marked);
                    self.databases = None;
                    if !self.refuse_database_change() {
                        self.drop_names(names);
                    }
                }
                _ => {}
            }
            return;
        }
        match key {
            Key::Tab if choice.creates && !choice.creating() => {
                if let Some(name) = choice.selected() {
                    if let Some(at) = choice.marked.iter().position(|item| item == &name) {
                        choice.marked.remove(at);
                    } else {
                        choice.marked.push(name);
                    }
                    choice.move_by(true);
                }
            }
            Key::Ctrl('d') if !choice.marked.is_empty() => choice.review_index = Some(0),
            Key::Escape => self.databases = None,
            Key::Up | Key::Ctrl('p') => choice.move_by(false),
            Key::Down | Key::Ctrl('n') => choice.move_by(true),
            Key::Enter if choice.creating() => {
                let name = choice.new_option().unwrap_or_default();
                if self.asks_before_creating() {
                    self.databases = None;
                    self.command = Some(format!("create database {}", database_name(&name)));
                } else {
                    self.create_database(&name);
                }
            }
            Key::Ctrl('d') if !choice.creating() => {
                let chosen = choice.selected();
                self.ask_to_drop(chosen);
            }
            Key::Enter => {
                let chosen = choice.selected();
                self.use_database(chosen);
            }
            other => choice.type_key(other),
        }
    }

    pub(super) fn use_database(&mut self, chosen: Option<String>) {
        self.databases = None;
        let Some(chosen) = chosen else {
            return;
        };
        if self.active_database.as_deref() == Some(chosen.as_str()) {
            return;
        }
        if let Err(error) = self.database.use_database(&chosen) {
            self.say(error.to_string());
            return;
        }

        self.active_database = Some(chosen.clone());
        self.forget_database();
        self.keys = self.database.primary_keys().unwrap_or_default();
        self.tables = match self.database.tables() {
            Ok(tables) => tables,
            Err(error) => {
                self.say(error.to_string());
                return;
            }
        };

        self.recall_folds();
        self.table_index = self.first_table_row();
        if self.tables.is_empty() {
            self.say(format!("{chosen} has no tables"));
            return;
        }
        self.load(false);
        self.say(format!("using {chosen}"));
    }

    fn forget_database(&mut self) {
        self.edits.forget();
        self.query.forget_schema();
        self.filter.clear();
        self.sort = None;
        self.filters = None;
        self.offset = 0;
        self.table_index = 0;
        self.tables.clear();
        self.headers.clear();
        self.rows.clear();
        self.raw.clear();
        self.kinds.clear();
        self.forget_links();
    }

    fn cannot_change_databases(&self) -> Option<&'static str> {
        if let Some(why) = one_database(self.connection.driver) {
            return Some(why);
        }
        if self.connection.read_only {
            return Some("this connection is marked read-only");
        }
        None
    }

    fn refuse_database_change(&mut self) -> bool {
        match self.cannot_change_databases() {
            Some(reason) => {
                self.say(reason);
                true
            }
            None => {
                self.hush();
                false
            }
        }
    }

    fn asks_before_creating(&self) -> bool {
        self.connection.is_production()
            && settings::with(|settings| settings.confirm_create_on_production)
    }

    pub(super) fn create_database(&mut self, typed: &str) {
        self.databases = None;
        if self.refuse_database_change() {
            return;
        }
        let name = database_name(typed);
        if name.is_empty() {
            self.command = Some("create database ".to_string());
            return;
        }

        let statement = format!("create database {}", self.database.quote(&name));
        if let Err(error) = self.run_on_server(&statement) {
            self.fail(format!("{error:#}"), Vec::new(), REFUSED);
            return;
        }

        self.use_database(Some(name.clone()));
        self.say(format!("created {name} · using it"));
    }

    fn ask_to_drop(&mut self, name: Option<String>) {
        self.databases = None;
        if self.refuse_database_change() {
            return;
        }
        if let Some(name) = name {
            self.command = Some(format!("drop database {name}"));
        }
    }

    pub(super) fn drop_database(&mut self, typed: &str) {
        if self.refuse_database_change() {
            return;
        }
        let name = database_name(typed);
        if name.is_empty() {
            self.command = Some("drop database ".to_string());
            return;
        }

        self.drop_names(vec![name]);
    }

    fn drop_names(&mut self, mut names: Vec<String>) {
        let active = self
            .active_database
            .clone()
            .filter(|name| names.contains(name));
        if let Some(name) = &active {
            let Some(step_aside) = self.somewhere_other_than(&names) else {
                self.say(format!(
                    "tql is using {name} and there is no other database to drop it from"
                ));
                return;
            };
            if let Err(error) = self.database.use_database(&step_aside) {
                self.fail(format!("{error:#}"), Vec::new(), REFUSED);
                return;
            }
            // Keep the original database available to restore on any failure.
            names.sort_by_key(|item| item == name);
        }

        for (done, name) in names.iter().enumerate() {
            let statement = format!("drop database {}", self.database.quote(name));
            if let Err(error) = self.run_on_server(&statement) {
                if let Some(original) = &active {
                    if self.database.use_database(original).is_err() {
                        self.pick_after_dropping();
                    }
                }
                self.fail(
                    format!(
                        "Dropped {done} of {}. Failed to drop {name}: {error:#}",
                        names.len()
                    ),
                    Vec::new(),
                    REFUSED,
                );
                return;
            }
        }

        if active.is_some() {
            self.pick_after_dropping();
        }
        if names.len() == 1 {
            self.say(format!("dropped {}", names[0]));
        } else {
            self.say(format!("dropped {} databases", names.len()));
        }
    }

    fn run_on_server(&mut self, statement: &str) -> anyhow::Result<()> {
        let started = Instant::now();
        let ran = self.database.run_server_wide(statement);
        if let Some(store) = &self.store {
            let error = ran.as_ref().err().map(|error| format!("{error:#}"));
            history::record(
                store,
                "tui",
                Execution {
                    connection_id: self.connection.id,
                    statement,
                    error: error.as_deref(),
                    rows: None,
                    duration_ms: started.elapsed().as_millis(),
                },
            );
        }
        ran.map(|_| ())
    }

    fn pick_after_dropping(&mut self) {
        let databases = self.database.databases().unwrap_or_default();
        self.active_database = None;
        self.forget_database();
        self.keys.clear();
        self.databases = (!databases.is_empty())
            .then(|| Choice::new("DATABASE", databases, "", !self.connection.read_only));
    }

    fn somewhere_other_than(&mut self, names: &[String]) -> Option<String> {
        let saved = self.connection.database.clone().unwrap_or_default();
        if !saved.is_empty() && !names.contains(&saved) {
            return Some(saved);
        }

        let others: Vec<String> = self
            .database
            .databases()
            .unwrap_or_default()
            .into_iter()
            .filter(|database| !names.contains(database))
            .collect();
        others
            .iter()
            .find(|database| !SYSTEM_DATABASES.contains(&database.as_str()))
            .or_else(|| others.first())
            .cloned()
    }
}

fn one_database(driver: Driver) -> Option<&'static str> {
    match driver {
        Driver::Sqlite => Some("a sqlite connection is one file"),
        Driver::Duckdb => Some("a duckdb connection is one file"),
        Driver::Libsql => Some("a libsql connection is one database"),
        _ => None,
    }
}
