// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 通用版本号比较。

use std::cmp::Ordering;

/// 比较点分数字版本，支持预发布后缀并忽略 build metadata。
///
/// 预发布版低于同核心版本的正式版；任一版本无法解析时返回 `None`。
pub fn compare_versions(left: &str, right: &str) -> Option<Ordering> {
    let (left_core, left_pre) = parse_version(left)?;
    let (right_core, right_pre) = parse_version(right)?;
    for index in 0..left_core.len().max(right_core.len()) {
        let left = left_core.get(index).copied().unwrap_or("");
        let right = right_core.get(index).copied().unwrap_or("");
        match compare_numeric(left, right) {
            Ordering::Equal => {}
            ordering => return Some(ordering),
        }
    }
    Some(match (left_pre, right_pre) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(left), Some(right)) => compare_prerelease(left, right),
    })
}

fn parse_version(version: &str) -> Option<(Vec<&str>, Option<&str>)> {
    let version = version.trim();
    let version = match version.split_once('+') {
        Some((version, build)) if valid_identifiers(build, false) => version,
        Some(_) => return None,
        None => version,
    };
    let (core, prerelease) = match version.split_once('-') {
        Some((core, prerelease)) if valid_identifiers(prerelease, true) => (core, Some(prerelease)),
        Some(_) => return None,
        None => (version, None),
    };
    let core = core.split('.').collect::<Vec<_>>();
    if core.is_empty() || core.iter().any(|part| !is_number(part)) {
        return None;
    }
    Some((core, prerelease))
}

fn valid_identifiers(value: &str, reject_numeric_leading_zero: bool) -> bool {
    !value.is_empty()
        && value.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && !(reject_numeric_leading_zero
                    && part.len() > 1
                    && part.starts_with('0')
                    && is_number(part))
        })
}

fn is_number(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
}

fn compare_numeric(left: &str, right: &str) -> Ordering {
    let left = left.trim_start_matches('0');
    let right = right.trim_start_matches('0');
    match left.len().cmp(&right.len()) {
        Ordering::Equal => left.cmp(right),
        ordering => ordering,
    }
}

fn compare_prerelease(left: &str, right: &str) -> Ordering {
    let left = left.split('.').collect::<Vec<_>>();
    let right = right.split('.').collect::<Vec<_>>();
    for index in 0..left.len().max(right.len()) {
        let (Some(left), Some(right)) = (left.get(index), right.get(index)) else {
            return left.len().cmp(&right.len());
        };
        let (left_numeric, right_numeric) = (is_number(left), is_number(right));
        let ordering = match (left_numeric, right_numeric) {
            (true, true) => compare_numeric(left, right),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => left.cmp(right),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_numeric_segments_with_zero_padding() {
        assert_eq!(compare_versions("1.2", "1.2.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("1.10", "1.9.9"), Some(Ordering::Greater));
        assert_eq!(compare_versions("2", "1.999.999"), Some(Ordering::Greater));
        assert_eq!(
            compare_versions("999999999999999999999999", "1000000000000000000000000"),
            Some(Ordering::Less)
        );
    }

    #[test]
    fn orders_prereleases_before_release() {
        assert_eq!(
            compare_versions("0.23.0-beta.1", "0.23.0"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("0.26.2-beta.1", "0.23.0"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_versions("1.0.0-alpha", "1.0.0-alpha.1"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-alpha.1", "1.0.0-alpha.beta"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-beta.11", "1.0.0-beta.2"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_versions("1.0.0-rc.1", "1.0.0-beta.11"),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn ignores_build_metadata() {
        assert_eq!(
            compare_versions("1.2.3+build.1", "1.2.3+build.2"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions("1.2.3-rc.1+linux", "1.2.3-rc.1+windows"),
            Some(Ordering::Equal)
        );
    }

    #[test]
    fn rejects_malformed_build_and_prerelease_identifiers() {
        for version in [
            "1.2.3+",
            "1.2.3+build..1",
            "1.2.3+build_1",
            "1.2.3-alpha_1",
            "1.2.3-alpha+",
            "1.2.3-rc.01",
            "1.2.3-01",
        ] {
            assert_eq!(compare_versions(version, "1.2.3"), None, "{version}");
        }
        assert_eq!(
            compare_versions("1.2.3-rc.1+01", "1.2.3-rc.1"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions("1.2.3-alpha+01", "1.2.3-alpha"),
            Some(Ordering::Equal)
        );
    }

    #[test]
    fn rejects_non_numeric_core_segments() {
        for version in ["", "0.15.x", "v1.2.3", "1..2", "1.2.3-", "1.2.3-a..b"] {
            assert_eq!(compare_versions(version, "1.0.0"), None, "{version}");
        }
        assert_eq!(
            compare_versions("1.2.3", "20.2.84-beta.1"),
            Some(Ordering::Less)
        );
    }
}
