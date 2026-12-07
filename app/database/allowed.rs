#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Allowed {
    pub values: Vec<String>,
    pub many: bool,
}

impl Allowed {
    pub fn one_of(values: Vec<String>) -> Option<Allowed> {
        (!values.is_empty()).then_some(Allowed {
            values,
            many: false,
        })
    }

    pub fn listed_in(full_type: &str) -> Option<Allowed> {
        let trimmed = full_type.trim();
        let opening = trimmed.find('(')?;
        let many = match trimmed[..opening].trim().to_lowercase().as_str() {
            "enum" => false,
            "set" => true,
            _ => return None,
        };
        let values = quoted(trimmed[opening + 1..].strip_suffix(')')?)?;
        (!values.is_empty()).then_some(Allowed { values, many })
    }

    pub fn joined(&self, picked: &[String]) -> String {
        self.values
            .iter()
            .filter(|value| picked.contains(value))
            .cloned()
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn split(&self, stored: &str) -> Vec<String> {
        stored
            .split(',')
            .filter(|part| self.values.iter().any(|value| value == part))
            .map(String::from)
            .collect()
    }
}

fn quoted(list: &str) -> Option<Vec<String>> {
    let mut values = Vec::new();
    let mut characters = list.chars().peekable();
    loop {
        while characters
            .next_if(|character| character.is_whitespace() || *character == ',')
            .is_some()
        {}
        match characters.next() {
            None => return Some(values),
            Some('\'') => {}
            Some(_) => return None,
        }
        let mut value = String::new();
        loop {
            match characters.next()? {
                '\'' if characters.next_if_eq(&'\'').is_some() => value.push('\''),
                '\'' => break,
                character => value.push(character),
            }
        }
        values.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(values: &[&str], many: bool) -> Option<Allowed> {
        Some(Allowed {
            values: values.iter().map(|value| value.to_string()).collect(),
            many,
        })
    }

    #[test]
    fn reads_a_mysql_enum_in_declared_order() {
        assert_eq!(
            Allowed::listed_in("enum('small','medium','large')"),
            listed(&["small", "medium", "large"], false)
        );
    }

    #[test]
    fn reads_a_mysql_set_as_many() {
        assert_eq!(
            Allowed::listed_in("set('read','write')"),
            listed(&["read", "write"], true)
        );
    }

    #[test]
    fn reads_a_duckdb_enum_with_spaces_and_doubled_quotes() {
        assert_eq!(
            Allowed::listed_in("ENUM('sad', 'it''s ok', 'happy, mostly')"),
            listed(&["sad", "it's ok", "happy, mostly"], false)
        );
    }

    #[test]
    fn leaves_other_types_alone() {
        assert_eq!(Allowed::listed_in("varchar(255)"), None);
        assert_eq!(Allowed::listed_in("decimal(18, 2)"), None);
        assert_eq!(Allowed::listed_in("enum"), None);
        assert_eq!(Allowed::listed_in("enum('unfinished"), None);
    }

    #[test]
    fn a_set_keeps_declared_order_and_drops_what_it_does_not_hold() {
        let allowed = listed(&["read", "write", "admin"], true).unwrap();
        assert_eq!(
            allowed.joined(&["admin".to_string(), "read".to_string()]),
            "read,admin"
        );
        assert_eq!(allowed.split("write,bogus,admin"), ["write", "admin"]);
        assert!(allowed.split("").is_empty());
    }
}
