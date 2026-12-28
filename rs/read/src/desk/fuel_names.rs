//! Chinese names and common spellings of catalog fuels. The names are data
//! in `fuel_names.json`, so no product identity is written in source code.
use serde::Deserialize;
use std::sync::LazyLock;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FuelName {
    code: String,
    name: String,
    name_zh: String,
    /// Other spellings that mean the same grade. A fuel without any keeps
    /// its label distinct from every other label.
    spellings: Vec<String>,
}

impl FuelName {
    fn is_spelled(&self, label: &str) -> bool {
        self.spellings
            .iter()
            .any(|spelling| spelling.eq_ignore_ascii_case(label))
    }

    fn matches(&self, label: &str) -> bool {
        self.code.eq_ignore_ascii_case(label)
            || self.name.eq_ignore_ascii_case(label)
            || self.is_spelled(label)
    }
}

static FUELS: LazyLock<Vec<FuelName>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("fuel_names.json")).expect("the fuel names are valid")
});

fn fuel(code: &str) -> Option<&'static FuelName> {
    FUELS.iter().find(|fuel| fuel.code == code)
}

pub(super) fn chinese(code: &str) -> Option<&'static str> {
    fuel(code).map(|fuel| fuel.name_zh.as_str())
}

/// Whether `label` is one of the other spellings of the catalog fuel `code`.
pub(super) fn is_spelling(code: &str, label: &str) -> bool {
    fuel(code).is_some_and(|fuel| fuel.is_spelled(label))
}

/// Whether two labels mean the same grade. A free-form product that is not
/// in the list equals only itself.
pub(super) fn same_grade(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
        || FUELS
            .iter()
            .filter(|fuel| !fuel.spellings.is_empty())
            .any(|fuel| fuel.matches(left) && fuel.matches(right))
}
