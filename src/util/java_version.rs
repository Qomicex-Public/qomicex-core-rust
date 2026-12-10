// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Java 运行时版本解析（纯无状态）：从 `release` 文件读大版本。

use std::path::Path;

/// 从运行时的 `release` 文件读 Java 大版本（`1.8.0_392` → 8，`21.0.1` → 21）。
///
/// 符号链接/包装脚本先 canonicalize 到真实可执行文件，再据其定位 JAVA_HOME。
/// 读不到 `release`、缺 `JAVA_VERSION=` 或版本非法 → None；
/// 内部哨兵值 `-1` 不当作成功结果暴露。
pub fn java_major_from_path(java_path: &Path) -> Option<i32> {
    let resolved = std::fs::canonicalize(java_path).unwrap_or_else(|_| java_path.to_path_buf());
    let home = resolved.parent()?.parent()?;
    let release = std::fs::read_to_string(home.join("release")).ok()?;
    let line = release
        .lines()
        .find_map(|line| line.strip_prefix("JAVA_VERSION="))?;
    parse_java_major(line.trim().trim_matches('"'))
}

/// 版本号取大版本：按 `.`/`_`/`-` 分段，`1.x` 取次段（`1.8.0_392` → 8），
/// 单独 `1` 仍为 1，非法/缺失 → None。
fn parse_java_major(version: &str) -> Option<i32> {
    let mut segments = version.split(['.', '_', '-']);
    let first = segments.next()?.parse::<i32>().ok()?;
    if first == 1 {
        match segments.next() {
            Some(legacy) => legacy.parse::<i32>().ok(),
            None => Some(1),
        }
    } else {
        Some(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_java_major_handles_separators_and_legacy() {
        assert_eq!(parse_java_major("1.8.0_392"), Some(8));
        assert_eq!(parse_java_major("21.0.1"), Some(21));
        assert_eq!(parse_java_major("21-ea"), Some(21));
        assert_eq!(parse_java_major("17"), Some(17));
        assert_eq!(parse_java_major("1"), Some(1));
        assert_eq!(parse_java_major(""), None);
        assert_eq!(parse_java_major("abc"), None);
        assert_eq!(parse_java_major("1.x"), None);
    }

    #[test]
    fn java_major_is_read_from_release_file() {
        let root = std::env::temp_dir().join(format!("qomicex-java-major-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let home = root.join("runtime-a");
        std::fs::create_dir_all(home.join("bin")).unwrap();
        std::fs::write(
            home.join("release"),
            "IMPLEMENTOR=\"Temurin\"\nJAVA_VERSION=\"21.0.1\"\n",
        )
        .unwrap();
        let exe = home
            .join("bin")
            .join(if cfg!(windows) { "java.exe" } else { "java" });
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(java_major_from_path(&exe), Some(21));

        // 版本只能来自 release 内容，目录名不参与。
        let legacy = root.join("runtime-b");
        std::fs::create_dir_all(legacy.join("bin")).unwrap();
        std::fs::write(legacy.join("release"), "JAVA_VERSION=\"1.8.0_392\"\n").unwrap();
        let legacy_exe = legacy.join("bin").join("java");
        std::fs::write(&legacy_exe, b"").unwrap();
        assert_eq!(java_major_from_path(&legacy_exe), Some(8));

        // 无 release → None
        let bare = root.join("bare");
        std::fs::create_dir_all(bare.join("bin")).unwrap();
        let bare_exe = bare.join("bin").join("java");
        std::fs::write(&bare_exe, b"").unwrap();
        assert_eq!(java_major_from_path(&bare_exe), None);

        assert_eq!(
            java_major_from_path(&root.join("missing").join("java")),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn java_major_follows_symlinked_wrapper() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("qomicex-java-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("real");
        std::fs::create_dir_all(home.join("bin")).unwrap();
        std::fs::write(home.join("release"), "JAVA_VERSION=\"17.0.9\"\n").unwrap();
        std::fs::write(home.join("bin").join("java"), b"").unwrap();

        let wrapper_dir = root.join("wrapper").join("bin");
        std::fs::create_dir_all(&wrapper_dir).unwrap();
        let link = wrapper_dir.join("java");
        symlink(home.join("bin").join("java"), &link).unwrap();
        assert_eq!(java_major_from_path(&link), Some(17));

        let _ = std::fs::remove_dir_all(&root);
    }
}
