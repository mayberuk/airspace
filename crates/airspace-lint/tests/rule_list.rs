const RULE_SOURCE: &str = include_str!("../src/rules.rs");
const RULE_LIST: &str = include_str!("../rule-ids.txt");

fn ids_in_rule_source(source: &str) -> Result<Vec<String>, String> {
    let (_, body) = source
        .split_once("fn id(self)")
        .ok_or_else(|| "rules.rs has no fn id(self) signature".to_owned())?;
    let body = body
        .lines()
        .map(str::trim_start)
        .take_while(|line| {
            !(line.starts_with("fn ") || line.starts_with("pub") && line.contains(" fn "))
        })
        .filter(|line| !line.starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let ids = body
        .split("=>")
        .skip(1)
        .map(|value| {
            let value = value.trim_start();
            value
                .strip_prefix('"')
                .and_then(|rest| rest.split_once('"'))
                .filter(|(_, after)| {
                    let after = after.trim_start();
                    after.is_empty() || after.starts_with([',', '}'])
                })
                .map(|(id, _)| id.to_owned())
                .ok_or_else(|| {
                    let arm = value.lines().next().unwrap_or_default();
                    format!("rules.rs fn id(self) has an arm that is not a string literal: {arm}")
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if ids.is_empty() {
        return Err("rules.rs fn id(self) has no string literal arms".to_owned());
    }
    Ok(ids)
}

fn list_problems(code_ids: &[String], listed: &str) -> Vec<String> {
    let mut listed_ids = std::collections::BTreeSet::new();
    let mut problems = Vec::new();
    for id in listed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        if !listed_ids.insert(id) {
            problems.push(format!("{id} is listed twice in rule-ids.txt"));
        } else if !code_ids.iter().any(|code_id| code_id == id) {
            problems.push(format!(
                "{id} is listed in rule-ids.txt but absent from Rule::id"
            ));
        }
    }
    for id in code_ids {
        if !listed_ids.contains(id.as_str()) {
            problems.push(format!(
                "{id} is missing from rule-ids.txt. Add the rule to dp's catalog and to rule-ids.txt."
            ));
        }
    }
    problems
}

#[test]
fn declared_ids_match_rule_source() {
    let ids = ids_in_rule_source(RULE_SOURCE).unwrap();
    let problems = list_problems(&ids, RULE_LIST);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn declared_ids_match_catalog_contract() {
    let listed: Vec<_> = RULE_LIST
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    assert_eq!(
        listed,
        [
            "fixed-port",
            "fixed-tmp-path",
            "shared-db-name",
            "global-env-mutation",
            "global-chdir",
            "sleep-sync",
        ]
    );
}

#[test]
fn a_new_rule_arm_requires_a_list_entry() {
    let last_arm = "Self::SleepSync => \"sleep-sync\",";
    for new_arm in [
        "Self::NewRule => \"new-rule\",",
        "Self::NewRule =>\n                \"new-rule\",",
    ] {
        let source = RULE_SOURCE.replace(last_arm, &format!("{last_arm}\n            {new_arm}"));
        let ids = ids_in_rule_source(&source).unwrap();
        assert_eq!(
            list_problems(&ids, RULE_LIST),
            [
                "new-rule is missing from rule-ids.txt. Add the rule to dp's catalog and to rule-ids.txt."
            ],
            "{new_arm}"
        );
    }
}

#[test]
fn an_arm_that_is_not_a_string_literal_is_an_error() {
    let last_arm = "Self::SleepSync => \"sleep-sync\",";
    for new_arm in [
        "Self::NewRule => NEW_RULE_ID,",
        "Self::NewRule => { \"new-rule\" }",
        "Self::NewRule => \"sleep-sync\".trim_end_matches(\"-sync\"),",
    ] {
        let source = RULE_SOURCE.replace(last_arm, &format!("{last_arm}\n            {new_arm}"));
        let error = ids_in_rule_source(&source).unwrap_err();
        assert!(
            error.starts_with("rules.rs fn id(self) has an arm that is not a string literal"),
            "{new_arm}: {error}"
        );
    }
}

#[test]
fn extra_and_repeated_ids_are_reported() {
    let ids = ids_in_rule_source(RULE_SOURCE).unwrap();
    for (added, expected) in [
        (
            "extra-rule",
            "extra-rule is listed in rule-ids.txt but absent from Rule::id",
        ),
        ("fixed-port", "fixed-port is listed twice in rule-ids.txt"),
    ] {
        let listed = format!("{RULE_LIST}\n \t# additional entry\n\t {added}  \n");
        assert_eq!(list_problems(&ids, &listed), [expected], "{added}");
    }
}

#[test]
fn absent_or_armless_id_function_is_an_error() {
    for (source, expected) in [
        (
            r#"fn other(self) { match self { Self::Rule => "other" } }"#,
            "rules.rs has no fn id(self) signature",
        ),
        (
            r#"fn id(self) { "no arm" }
                pub(super) fn other(self) {
                    match self { Self::Rule => "other" }
                }"#,
            "rules.rs fn id(self) has no string literal arms",
        ),
    ] {
        assert_eq!(ids_in_rule_source(source).unwrap_err(), expected);
    }
}
