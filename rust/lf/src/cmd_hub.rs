//! `hub`: opens the native desktop app (`lf-desktop`).

use anyhow::Result;

use crate::desktop_launch::Launcher;
use crate::pyfmt::str_repr;
use crate::{usage, Io};

/// Valid canonical Hub pages (matching `lf_ui::hub_route::HUB_PAGES`).
pub const HUB_PAGES: [&str; 10] = [
    "Home",
    "Ask",
    "Hot Phrases",
    "Dictionary",
    "Prompts",
    "Meetings",
    "History",
    "Style",
    "Models",
    "Settings",
];

/// Case-insensitive choice matching `HUB_PAGES`: returns the canonical name.
pub fn page_choice(value: &str) -> Result<&'static str> {
    let fold = caseless::default_case_fold_str;
    let folded = fold(value);
    if let Some(page) = HUB_PAGES.iter().find(|page| fold(page) == folded) {
        return Ok(page);
    }
    let choices: Vec<String> = HUB_PAGES.iter().map(|page| str_repr(&fold(page))).collect();
    usage(format!(
        "Invalid value for '--page': {} is not one of {}.",
        str_repr(value),
        choices.join(", ")
    ))
}

pub(crate) fn run(page: Option<String>, io: &mut Io<'_>) -> Result<()> {
    let explicit = page.as_deref().map(page_choice).transpose()?;
    Launcher::system().launch(explicit, io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CliError;

    #[test]
    fn pages_are_case_insensitive_and_canonical() {
        assert_eq!(page_choice("hot phrases").unwrap(), "Hot Phrases");
        assert_eq!(page_choice("SETTINGS").unwrap(), "Settings");
        assert_eq!(page_choice("ſtyle").unwrap(), "Style");
        for bad in ["hot  phrases", " Home", "", "x"] {
            let err = page_choice(bad).unwrap_err();
            assert!(
                matches!(err.downcast_ref(), Some(CliError::Usage(_))),
                "{bad:?}"
            );
        }
        assert_eq!(
            page_choice("x").unwrap_err().to_string(),
            "Invalid value for '--page': 'x' is not one of 'home', 'ask', 'hot phrases', \
             'dictionary', 'prompts', 'meetings', 'history', 'style', 'models', 'settings'."
        );
    }

    #[test]
    fn pages_match_lf_ui() {
        // A Windows checkout may have CRLF line endings.
        let source = include_str!("../../lf-ui/src/hub_route.rs").replace("\r\n", "\n");
        let quoted: Vec<String> = HUB_PAGES
            .iter()
            .map(|page| format!("    \"{page}\",\n"))
            .collect();
        assert!(source.contains(&format!(
            "pub const HUB_PAGES: [&str; 10] = [\n{}];",
            quoted.concat()
        )));
    }
}
