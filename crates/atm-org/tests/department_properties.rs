//! Generated cases for the documented department file contract.

use atm_org::{
    department::{parse_department, Department, DepartmentError},
    AgentId,
};
use proptest::{
    prelude::*,
    test_runner::{Config, RngAlgorithm, RngSeed, TestCaseError, TestRunner},
};
use std::fmt::Write as _;

const HEADER: &str = "title='Équipe'\nprojects=['alpha']\n";
const CASES: u32 = 128;

fn runner(seed: u64) -> TestRunner {
    TestRunner::new(Config {
        cases: CASES,
        rng_algorithm: RngAlgorithm::ChaCha,
        rng_seed: RngSeed::Fixed(seed),
        failure_persistence: None, // Reproduce the same cases without writing a file.
        ..Config::default()
    })
}

fn parse(suffix: &str) -> Result<Department, TestCaseError> {
    parse_department("generated", &format!("{HEADER}{suffix}"))
        .map_err(|error| TestCaseError::fail(format!("{suffix:?}: {error:?}")))
}

// Breaks caught: losing the cap, requiring it on a table, or changing row order.
#[test]
fn mixed_and_expanded_rosters_preserve_patterns_caps_and_order() {
    let seat = ("[a-z][a-z0-9-]{0,20}", any::<bool>()).prop_map(|(stem, numbered)| {
        let tail = if numbered { "-*" } else { "" };
        format!("alpha/crew-{stem}{tail}")
    });
    let cap = prop_oneof![Just(1_u64), Just(i64::MAX as u64), 2_u64..i64::MAX as u64];
    runner(0xd501)
        .run(
            &(seat.clone(), seat.clone(), seat, cap, 0_usize..3),
            |(bare, uncapped, capped, max, rotate)| {
                let mut inline = [
                    format!("'{bare}'"),
                    format!("{{seats='{uncapped}'}}"),
                    format!("{{max={max},seats='{capped}'}}"),
                ];
                let mut expected = [(bare, None), (uncapped, None), (capped, Some(max))];
                inline.rotate_left(rotate);
                expected.rotate_left(rotate);
                let mixed = parse(&format!("roster=[{}]\n", inline.join(",")))?;

                let mut tables = String::new();
                for (seats, cap) in &expected {
                    writeln!(tables, "[[roster]]\nseats='{seats}'").unwrap();
                    if let Some(cap) = cap {
                        writeln!(tables, "max={cap}").unwrap();
                    }
                }
                let expanded = parse(&tables)?;
                prop_assert_eq!(&mixed.roster, &expanded.roster);
                let actual = mixed
                    .roster
                    .iter()
                    .map(|entry| (entry.seats.to_string(), entry.max.map(|n| n.get())))
                    .collect::<Vec<_>>();
                prop_assert_eq!(actual, expected);
                Ok(())
            },
        )
        .unwrap();
}

// Breaks caught: generic globbing, searching rather than anchoring, allowing
// the empty/non-ASCII suffix, or interpreting the suffix as a bounded number.
#[test]
fn numbered_seats_require_only_ascii_digits_after_the_matched_prefix() {
    runner(0xd502)
        .run(
            &(
                "[a-z][a-z0-9]{0,8}",
                "[0-9]{1,10}",
                "[0-9]{1,4}",
                "[a-z]{1,5}",
            ),
            |(tag, digits, prefix_digits, word)| {
                let stem = format!("{tag}-");
                let numbered_stem = format!("{stem}{prefix_digits}");
                let exact = format!("{stem}{digits}");
                let dept = parse(&format!(
                    "roster=['alpha/{stem}*','alpha/{numbered_stem}*','alpha/{exact}']\n"
                ))?;
                let [numbered, numbered_after_digits, literal] = dept.roster.as_slice() else {
                    return Err(TestCaseError::fail("expected three roster entries"));
                };
                let longest = "9".repeat(32 - stem.len());
                for (project, name, expected) in [
                    ("alpha", exact.clone(), true),
                    ("alpha", format!("{stem}0"), true),
                    ("alpha", format!("{stem}0{digits}"), true),
                    ("alpha", format!("{stem}{longest}"), true),
                    ("alpha", stem.clone(), false),
                    ("alpha", format!("{stem}{word}"), false),
                    ("alpha", format!("{stem}{word}-{digits}"), false),
                    ("alpha", format!("{stem}{digits}x{digits}"), false),
                    ("alpha", format!("{stem}{digits}x"), false),
                    ("alpha", format!("other-{exact}"), false),
                    ("beta", exact.clone(), false),
                ] {
                    let id: AgentId = format!("{project}/{name}").parse().unwrap();
                    prop_assert_eq!(numbered.matches(&id), expected, "seat {}", id);
                }
                // AgentId's text parser already rejects Unicode; pass a raw ID
                // to check the roster matcher itself, not that parser.
                let unicode = AgentId {
                    project: "alpha".parse().unwrap(),
                    name: format!("{stem}{digits}١"),
                };
                prop_assert!(!numbered.matches(&unicode), "seat {}", unicode);

                let at_stem = format!("alpha/{numbered_stem}").parse().unwrap();
                let beyond_stem = format!("alpha/{numbered_stem}{digits}").parse().unwrap();
                prop_assert!(!numbered_after_digits.matches(&at_stem));
                prop_assert!(numbered_after_digits.matches(&beyond_stem));
                let same = format!("alpha/{exact}").parse().unwrap();
                let extension = format!("alpha/{exact}0").parse().unwrap();
                prop_assert!(literal.matches(&same));
                prop_assert!(!literal.matches(&extension));
                Ok(())
            },
        )
        .unwrap();
}

// Breaks caught: treating a model star like a seat star, folding case, matching
// an interior substring, or accepting an empty or misplaced star pattern.
#[test]
fn model_patterns_in_files_are_exact_or_prefix_and_reject_bad_stars() {
    runner(0xd503)
        .run(
            &("[a-z][a-z0-9-]{0,10}", "[a-z0-9.]{1,12}", "[a-z-]{1,8}"),
            |(vendor, family, variant)| {
                let model = format!("{vendor}/model-{family}");
                let dept = parse(&format!("[spend]\nmodels=['{model}','{model}*','*','(default)']\n"))?;
                let Some(patterns) = dept.spend.and_then(|spend| spend.models) else {
                    return Err(TestCaseError::fail("models disappeared from parsed file"));
                };
                for (candidate, expected) in [
                    (model.clone(), [true, true, true, false]),
                    (format!("{model}:{variant}"), [false, true, true, false]),
                    (format!("{model}{variant}"), [false, true, true, false]),
                    (format!("pre-{model}"), [false, false, true, false]),
                    (model.to_ascii_uppercase(), [false, false, true, false]),
                    ("(default)".into(), [false, false, true, true]),
                    (String::new(), [false, false, true, false]),
                ] {
                    let actual = patterns
                        .iter()
                        .map(|pattern| pattern.allows(&candidate))
                        .collect::<Vec<_>>();
                    prop_assert_eq!(actual, expected, "candidate {:?}", candidate);
                }
                for invalid in [String::new(), format!("{vendor}*{family}"), format!("{model}**")] {
                    let text = format!("{HEADER}[spend]\nmodels=['{invalid}']\n");
                    let result = parse_department("generated", &text);
                    prop_assert!(
                        matches!(&result, Err(DepartmentError::ModelPattern(value)) if value == &invalid),
                        "pattern {:?}: {:?}", invalid, result
                    );
                }
                Ok(())
            },
        )
        .unwrap();
}

// Breaks caught: stripping the table's source span, miscounting Unicode or
// CRLF around it, or accepting a non-positive or non-integer cap.
#[test]
fn roster_errors_report_the_bad_row_with_shifted_source_lines() {
    runner(0xd504)
        .run(
            &("[a-z0-9]{1,16}", 0_usize..24, any::<bool>(), 1_i32..1000),
            |(label, padding, crlf, negative)| {
                let before = format!("{HEADER}{}", format!("# 配置 {label}\n\n").repeat(padding));
                for (row, line, field) in [
                    ("roster=[\n 'alpha/lead',\n {seats='alpha/crew-*',unexpected=1},\n]\n".into(), 5, Some("unexpected")),
                    ("[[roster]]\nseats='alpha/crew-*'\nmax=2\nunexpected=1\n".into(), 6, Some("unexpected")),
                    ("roster=[\n {seats='alpha/crew-*',max=0},\n]\n".into(), 4, None),
                    (format!("roster=[\n {{seats='alpha/crew-*',max=-{negative}}},\n]\n"), 4, None),
                    ("[[roster]]\nseats='alpha/crew-*'\nmax='two'\n".into(), 5, None),
                ] {
                    let text = format!("{before}{row}");
                    let text = if crlf { text.replace('\n', "\r\n") } else { text };
                    let expected = line + 2 * padding;
                    let result = parse_department("generated", &text);
                    let error = match result {
                        Err(error) => error,
                        Ok(_) => return Err(TestCaseError::fail(format!("accepted {row:?}"))),
                    };
                    prop_assert!(
                        matches!(&error, DepartmentError::Toml { line: Some(actual), .. } if *actual == expected),
                        "expected line {} for {:?}, got {:?}", expected, row, error
                    );
                    if let Some(field) = field {
                        let message = error.to_string();
                        prop_assert!(message.contains(&format!("unknown field `{field}`")), "{}", message);
                    }
                }
                Ok(())
            },
        )
        .unwrap();
}
