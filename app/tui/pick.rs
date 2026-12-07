use crate::database::Allowed;
use crate::settings;
use crate::terminal::prelude::*;
use ratatui::buffer::Buffer;

use super::chrome::{Island, Modal, theme};
use super::text::{pad, truncate, width, window};

const ROWS: usize = 10;
const NARROWEST: usize = 34;
const NULL: &str = "NULL";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picked {
    Open,
    Cancelled,
    Chosen(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    Value(String),
    Null,
}

#[derive(Debug, Clone)]
pub struct Pick {
    pub column: String,
    allowed: Allowed,
    nullable: bool,
    current: Option<Option<String>>,
    picked: Vec<String>,
    index: usize,
    query: String,
    filtering: bool,
    vim: bool,
}

impl Pick {
    pub fn new(
        column: &str,
        allowed: &Allowed,
        nullable: bool,
        current: Option<Option<&str>>,
    ) -> Self {
        let vim = settings::with(|settings| settings.sql_vim);
        let current = current.map(|value| value.map(String::from));
        let picked = match &current {
            Some(Some(stored)) if allowed.many => allowed.split(stored),
            _ => Vec::new(),
        };
        let mut pick = Pick {
            column: column.to_string(),
            allowed: allowed.clone(),
            nullable,
            current,
            picked,
            index: 0,
            query: String::new(),
            filtering: !vim,
            vim,
        };
        pick.index = pick
            .rows()
            .iter()
            .position(|row| pick.holds(row))
            .unwrap_or(0);
        pick
    }

    pub fn handle(&mut self, key: Key) -> Picked {
        match key {
            Key::Escape if self.vim && self.filtering => self.stop_filtering(true),
            Key::Escape => return Picked::Cancelled,
            Key::Enter if self.vim && self.filtering => self.stop_filtering(false),
            Key::Enter => return self.choose(),
            Key::Up | Key::Ctrl('p') => self.move_by(-1),
            Key::Down | Key::Ctrl('n') => self.move_by(1),
            Key::Char(' ') if self.allowed.many => self.toggle(),
            Key::Char('j') if !self.filtering => self.move_by(1),
            Key::Char('k') if !self.filtering => self.move_by(-1),
            Key::Char('g') if !self.filtering => self.index = 0,
            Key::Char('G') if !self.filtering => self.index = self.rows().len().saturating_sub(1),
            Key::Char('/') if !self.filtering => self.filtering = true,
            Key::Char(character) if self.filtering => self.filter(|query| query.push(character)),
            Key::Backspace | Key::Ctrl('h') if self.filtering => self.filter(|query| {
                query.pop();
            }),
            Key::Ctrl('u') if self.filtering => self.filter(String::clear),
            _ => {}
        }
        Picked::Open
    }

    pub fn paste(&mut self, text: &str) {
        if !self.filtering {
            return;
        }
        let line: String = text
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        self.filter(|query| query.push_str(&line));
    }

    pub fn hint(&self) -> &'static str {
        match (self.vim && !self.filtering, self.allowed.many) {
            (true, false) => "j/k move  / filter  ↵ pick  esc cancel",
            (true, true) => "j/k move  space picks  / filter  ↵ keep  esc cancel",
            (false, false) => "↑↓ move  type to filter  ↵ pick  esc cancel",
            (false, true) => "↑↓ move  space picks  type to filter  ↵ keep  esc cancel",
        }
    }

    pub fn draw_modal(&self, buffer: &mut Buffer, frame_width: u16, frame_height: u16) {
        let box_width = frame_width
            .saturating_sub(4)
            .min(self.natural_width() as u16);
        let height = frame_height.saturating_sub(2).min(self.height());
        let island = Island {
            title: self.title(),
            content: self.content(
                box_width.saturating_sub(2) as usize,
                height.saturating_sub(2) as usize,
            ),
            ..Island::default()
        };
        Modal::new(frame_width, 1, frame_height, box_width).draw(buffer, island, height);
    }

    fn title(&self) -> String {
        match self.allowed.many {
            true => format!("{}  ·  any of", self.column),
            false => format!("{}  ·  one of", self.column),
        }
    }

    fn rows(&self) -> Vec<Row> {
        let needle = self.query.trim().to_lowercase();
        let matches = |text: &str| needle.is_empty() || text.to_lowercase().contains(&needle);
        let mut rows: Vec<Row> = self
            .allowed
            .values
            .iter()
            .filter(|value| matches(value))
            .map(|value| Row::Value(value.clone()))
            .collect();
        if self.nullable && matches(NULL) {
            rows.push(Row::Null);
        }
        rows
    }

    fn holds(&self, row: &Row) -> bool {
        match (row, &self.current) {
            (Row::Null, Some(None)) => true,
            (Row::Value(value), Some(Some(_))) if self.allowed.many => {
                self.picked.first() == Some(value)
            }
            (Row::Value(value), Some(Some(current))) => value == current,
            _ => false,
        }
    }

    fn choose(&self) -> Picked {
        let row = self.rows().into_iter().nth(self.index);
        match (row, self.allowed.many) {
            (Some(Row::Null), _) => Picked::Chosen(None),
            (_, true) => Picked::Chosen(Some(self.allowed.joined(&self.picked))),
            (Some(Row::Value(value)), false) => Picked::Chosen(Some(value)),
            (None, false) => Picked::Open,
        }
    }

    fn toggle(&mut self) {
        let Some(Row::Value(value)) = self.rows().into_iter().nth(self.index) else {
            return;
        };
        match self.picked.iter().position(|picked| *picked == value) {
            Some(at) => {
                self.picked.remove(at);
            }
            None => self.picked.push(value),
        }
    }

    fn move_by(&mut self, step: isize) {
        let count = self.rows().len() as isize;
        if count == 0 {
            return;
        }
        self.index = (self.index as isize + step).rem_euclid(count) as usize;
    }

    fn filter(&mut self, change: impl FnOnce(&mut String)) {
        change(&mut self.query);
        self.index = 0;
    }

    fn stop_filtering(&mut self, clearing: bool) {
        self.filtering = false;
        if clearing {
            self.filter(String::clear);
        }
    }

    fn natural_width(&self) -> usize {
        let longest = self
            .allowed
            .values
            .iter()
            .map(|value| width(value))
            .chain([width(&self.title()), width(self.hint())])
            .max()
            .unwrap_or(0);
        NARROWEST.max(longest + 12)
    }

    fn height(&self) -> u16 {
        (self.allowed.values.len() + usize::from(self.nullable)).clamp(1, ROWS) as u16 + 7
    }

    fn content(&self, inner_width: usize, inner_height: usize) -> Vec<Line<'static>> {
        let mut lines = vec![Line::raw(""), self.query_line(), Line::raw("")];
        let rows = self.rows();
        let room = inner_height.saturating_sub(lines.len() + 3).max(1);
        if rows.is_empty() {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("nothing matches", theme::dim()),
            ]));
        }
        let start = window(self.index, rows.len(), room);
        for (at, row) in rows.iter().enumerate().skip(start).take(room) {
            lines.push(self.row_line(row, at == self.index, inner_width));
        }
        lines.extend((lines.len()..inner_height.saturating_sub(2)).map(|_| Line::raw("")));
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                truncate(self.hint(), inner_width.saturating_sub(2)),
                theme::dim(),
            ),
        ]));
        lines.truncate(inner_height);
        lines
    }

    fn query_line(&self) -> Line<'static> {
        if !self.filtering && self.query.is_empty() {
            return Line::from(vec![
                Span::raw("  "),
                Span::styled("/ filters", theme::dim()),
            ]);
        }
        let mut spans = vec![
            Span::raw("  "),
            Span::styled("/", theme::dim()),
            Span::raw(self.query.clone()),
        ];
        if self.filtering {
            spans.push(Span::styled(" ", theme::cursor()));
        }
        Line::from(spans)
    }

    fn row_line(&self, row: &Row, here: bool, inner_width: usize) -> Line<'static> {
        let marker = match (row, self.allowed.many) {
            (Row::Value(value), true) if self.picked.contains(value) => "[x] ",
            (Row::Value(_), true) => "[ ] ",
            (Row::Null, true) => "    ",
            _ if self.holds(row) => "● ",
            _ => "  ",
        };
        let label = match row {
            Row::Value(value) => value.as_str(),
            Row::Null => NULL,
        };
        let text = pad(
            &format!(
                "  {marker}{}",
                truncate(label, inner_width.saturating_sub(4 + marker.len()))
            ),
            inner_width,
        );
        match (here, row) {
            (true, _) => Line::styled(text, theme::selection()),
            (false, Row::Null) => Line::styled(text, theme::dim()),
            (false, Row::Value(_)) => Line::raw(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{self, Settings};

    fn sizes() -> Allowed {
        Allowed::listed_in("enum('small','medium','large')").unwrap()
    }

    fn vim(enabled: bool) {
        let mut configured = Settings::default();
        configured.sql_vim = enabled;
        settings::install(configured);
    }

    fn press(pick: &mut Pick, keys: &str) -> Picked {
        let mut outcome = Picked::Open;
        for character in keys.chars() {
            outcome = pick.handle(match character {
                '\n' => Key::Enter,
                '\x1b' => Key::Escape,
                other => Key::Char(other),
            });
        }
        outcome
    }

    #[test]
    fn starts_on_the_value_the_cell_holds() {
        vim(false);
        let pick = Pick::new("size", &sizes(), false, Some(Some("medium")));
        assert_eq!(pick.choose(), Picked::Chosen(Some("medium".to_string())));
    }

    #[test]
    fn offers_null_only_when_the_column_takes_it() {
        vim(false);
        let mut nullable = Pick::new("size", &sizes(), true, Some(None));
        assert_eq!(nullable.choose(), Picked::Chosen(None));
        nullable.handle(Key::Down);
        assert_eq!(nullable.choose(), Picked::Chosen(Some("small".to_string())));

        let required = Pick::new("size", &sizes(), false, Some(None));
        assert!(!required.rows().contains(&Row::Null));
    }

    #[test]
    fn typing_filters_without_vim_and_arrows_wrap() {
        vim(false);
        let mut pick = Pick::new("size", &sizes(), false, None);
        assert_eq!(
            press(&mut pick, "l\n"),
            Picked::Chosen(Some("small".to_string()))
        );

        let mut wrapping = Pick::new("size", &sizes(), false, None);
        wrapping.handle(Key::Up);
        assert_eq!(wrapping.choose(), Picked::Chosen(Some("large".to_string())));
    }

    #[test]
    fn vim_moves_with_j_and_k_and_filters_after_a_slash() {
        vim(true);
        let mut pick = Pick::new("size", &sizes(), false, None);
        assert_eq!(
            press(&mut pick, "jjk\n"),
            Picked::Chosen(Some("medium".to_string()))
        );

        let mut filtered = Pick::new("size", &sizes(), false, None);
        assert_eq!(press(&mut filtered, "/lar\n"), Picked::Open);
        assert_eq!(
            press(&mut filtered, "\n"),
            Picked::Chosen(Some("large".to_string()))
        );
        assert_eq!(press(&mut filtered, "\x1b"), Picked::Cancelled);
    }

    #[test]
    fn a_set_picks_several_with_space_and_keeps_them_in_declared_order() {
        vim(true);
        let permissions = Allowed::listed_in("set('read','write','admin')").unwrap();
        let mut pick = Pick::new("grants", &permissions, false, Some(Some("write")));
        assert_eq!(
            press(&mut pick, " k G \n"),
            Picked::Chosen(Some("read,admin".to_string()))
        );
    }

    #[test]
    fn escape_cancels() {
        vim(false);
        let mut pick = Pick::new("size", &sizes(), false, None);
        assert_eq!(press(&mut pick, "\x1b"), Picked::Cancelled);
    }
}
