//! Whether PostgreSQL's `synchronous_standby_names` could count Straum
//! as a synchronous standby. The setting lists names, bare or in double
//! quotes, alone or inside `FIRST n (..)`, `ANY n (..)` or `n (..)`; `*`
//! names any standby.

/// The name that stands for any standby.
const ANY_STANDBY: &str = "*";

/// Whether `setting` has `application_name`, or any standby, as a word.
/// PostgreSQL compares the two without regard to ASCII case, quoted or
/// not (`SyncRepGetStandbyPriority` in `syncrep.c`).
// A quoted name with a space or a comma counts as several words. So a
// standby named `"straum, b"` is refused too, and no name is missed.
pub(super) fn names_standby(setting: &str, application_name: &str) -> bool {
    for word in setting.split(ends_word) {
        if word == ANY_STANDBY || word.eq_ignore_ascii_case(application_name) {
            return true;
        }
    }
    false
}

fn ends_word(character: char) -> bool {
    character.is_whitespace() || matches!(character, ',' | '(' | ')' | '"')
}

#[cfg(test)]
mod tests {
    use super::names_standby;

    #[test]
    fn a_setting_that_could_name_straum() {
        for setting in [
            "*",
            "straum",
            "STRAUM",
            "a, straum",
            "a,straum",
            "\"straum\"",
            "\"Straum\"",
            "FIRST 1 (a, straum)",
            "first 2(a,*)",
            "ANY 1 (*)",
            "any 1 (a, \"straum\")",
            "2 (straum, b)",
            "a, *",
        ] {
            assert!(names_standby(setting, "straum"), "{setting}");
        }
    }

    #[test]
    fn a_setting_that_names_other_standbys() {
        for setting in [
            "",
            "  ",
            "a",
            "a, b",
            "straum_replica",
            "FIRST 1 (a, b)",
            "ANY 2 (a, b, c)",
            "1 (a)",
        ] {
            assert!(!names_standby(setting, "straum"), "{setting}");
        }
    }
}
