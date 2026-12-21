#![allow(clippy::unwrap_used, clippy::expect_used)]
// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

//! Property tests: version ordering is a total order.
//!
//! For every pair and triple of generated version strings, `Version`'s `Ord` and
//! `compare_versions` (semver and date formats) must be reflexive, antisymmetric
//! (`cmp(a, b) == cmp(b, a).reverse()`) and transitive, and `Version`'s `Ord` must agree with
//! its `Eq`. Strings come from a structured generator (prefix, 1 to 4 numeric parts,
//! suffix, separators, padding) so most inputs parse, plus each input has a 1-in-9 chance of being raw text, which
//! usually does not, to cover the raw-string fallback.
//!
//! (bolero would fit, but its derive crate pins `indexmap =2.11.2`, which conflicts with
//! `toml` 1.1 in this workspace's lockfile; proptest has no such pin.)

use std::cmp::Ordering;

use astro_up_core::engine::version_cmp::{VersionFormat, compare_versions};
use astro_up_core::types::Version;
use proptest::prelude::*;

/// Version-like text that mostly parses (prefix, 1 to 4 numeric parts, suffix), or raw
/// text that usually does not (the raw-string fallback).
fn version_text() -> impl Strategy<Value = String> {
    prop_oneof![
        8 => "[vV ]?[0-9]{1,3}(\\.[0-9]{1,3}){0,3}( SP2| HF3|-rc\\.1|-beta|\\+build5| x_y)?",
        1 => "\\PC{0,12}",
    ]
}

/// Calendar dates (the day stops at 28) with one separator used twice, padded or not, with
/// and without trailing text. Mixed separators and impossible dates such as `2026.2.30` do
/// not parse, and `compare_versions` compares unparseable text by string against a parsed
/// date, which is not transitive (see the known-defect test below).
fn date_text() -> impl Strategy<Value = String> {
    (
        2000u32..2060,
        1u32..=12,
        1u32..=28,
        prop::bool::ANY,
        prop::bool::ANY,
        0usize..4,
    )
        .prop_map(|(year, month, day, dash, padded, suffix)| {
            let sep = if dash { '-' } else { '.' };
            let suffix = ["", "-beta", ".1", "x"][suffix];
            if padded {
                format!("{year}{sep}{month:02}{sep}{day:02}{suffix}")
            } else {
                format!("{year}{sep}{month}{sep}{day}{suffix}")
            }
        })
}

/// The order laws for a comparison function over three values: reflexive, antisymmetric
/// (`cmp(a, b) == cmp(b, a).reverse()`) and transitive.
fn check_total_order(a: &str, b: &str, c: &str, cmp: impl Fn(&str, &str) -> Ordering) {
    for (x, y) in [(a, b), (b, c), (a, c)] {
        assert_eq!(
            cmp(x, y),
            cmp(y, x).reverse(),
            "antisymmetry: {x:?} vs {y:?}"
        );
    }
    for x in [a, b, c] {
        assert_eq!(cmp(x, x), Ordering::Equal, "reflexivity: {x:?}");
    }
    for (x, y, z) in [
        (a, b, c),
        (a, c, b),
        (b, a, c),
        (b, c, a),
        (c, a, b),
        (c, b, a),
    ] {
        if cmp(x, y) != Ordering::Greater && cmp(y, z) != Ordering::Greater {
            assert_ne!(
                cmp(x, z),
                Ordering::Greater,
                "transitivity: {x:?} <= {y:?} <= {z:?}"
            );
        }
        if cmp(x, y) == Ordering::Equal && cmp(y, z) == Ordering::Equal {
            assert_eq!(
                cmp(x, z),
                Ordering::Equal,
                "equality chain: {x:?} {y:?} {z:?}"
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// `Version`'s `Ord` is a total order that agrees with its `Eq`.
    #[test]
    fn version_ord_is_a_total_order(a in version_text(), b in version_text(), c in version_text()) {
        check_total_order(&a, &b, &c, |x, y| Version::parse(x).cmp(&Version::parse(y)));
        for (x, y) in [(&a, &b), (&b, &c), (&a, &c)] {
            let (x, y) = (Version::parse(x), Version::parse(y));
            prop_assert_eq!(x.cmp(&y) == Ordering::Equal, x == y);
            prop_assert_eq!(x.partial_cmp(&y), Some(x.cmp(&y)));
        }
    }

    #[test]
    fn compare_semver_is_a_total_order(a in version_text(), b in version_text(), c in version_text()) {
        check_total_order(&a, &b, &c, |x, y| compare_versions(x, y, &VersionFormat::Semver));
    }

    #[test]
    fn compare_date_is_a_total_order(a in date_text(), b in date_text(), c in date_text()) {
        check_total_order(&a, &b, &c, |x, y| compare_versions(x, y, &VersionFormat::Date));
    }
}

/// Known defect, pinned so the generator's exclusion stays honest: with the Date format, an
/// unparseable string is compared by text against a parsed date, so
/// `2026.3.5` < `2026.10.1` (dates), `2026.10.1` < `2026.2` and `2026.2` < `2026.3.5` (text)
/// is a cycle. `compare_semver` avoids this by sorting unparseable strings below parsed
/// ones; changing the Date arm would also change `date_format_unparsable_fallback`, so it is
/// reported instead of fixed here.
#[test]
fn compare_date_unparseable_text_makes_a_cycle_known_defect() {
    let cmp = |x: &str, y: &str| compare_versions(x, y, &VersionFormat::Date);
    let (a, b, c) = ("2026.3.5", "2026.10.1", "2026.2");
    assert_eq!(
        (cmp(a, b), cmp(b, c), cmp(c, a)),
        (Ordering::Less, Ordering::Less, Ordering::Less)
    );
}

/// Every generated date parses, so the Date property never reaches the string fallback.
#[test]
fn generated_dates_all_parse() {
    use astro_up_core::engine::version_cmp::parse_date;
    let mut runner = proptest::test_runner::TestRunner::default();
    runner
        .run(&date_text(), |text| {
            prop_assert!(parse_date(&text).is_some(), "{text}");
            Ok(())
        })
        .unwrap();
}
