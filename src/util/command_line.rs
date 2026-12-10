// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 命令行字符串切分（对应 Windows `CommandLineToArgvW` 规则）。
//!
//! 启动器后端把 JVM/游戏参数字符串按同一套规则切分后传给 `Command`，
//! 安装器（java 处理器）也用它避免把整串当单个参数。

/// 将命令行参数字符串切分为参数数组。
///
/// 规则：
/// - 双引号切换引号状态；引号内空白不切分
/// - 反斜杠转义：`\` + `"` 时偶数个 `\` → 半数 `\` + 引号开关；奇数个 `\` → 半数 `\` + 字面 `"`
/// - `""` 空参数保留为空字符串项（any_content 标记）
pub fn split_command_line(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut any_content = false;
    let mut chars = line.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let mut count = 1;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    count += 1;
                }
                if chars.peek() == Some(&'"') {
                    current.push_str(&"\\".repeat(count / 2));
                    if count % 2 == 1 {
                        current.push('"');
                    } else {
                        chars.next();
                        in_quotes = !in_quotes;
                    }
                    any_content = true;
                } else {
                    current.push_str(&"\\".repeat(count));
                    any_content = true;
                }
            }
            '"' => {
                in_quotes = !in_quotes;
                any_content = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if any_content {
                    args.push(std::mem::take(&mut current));
                    any_content = false;
                }
            }
            c => {
                current.push(c);
                any_content = true;
            }
        }
    }
    if any_content {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_line_basic() {
        assert_eq!(
            split_command_line("-Xmx2G -jar game.jar"),
            vec!["-Xmx2G", "-jar", "game.jar"]
        );
    }

    #[test]
    fn split_command_line_quoted_spaces() {
        assert_eq!(
            split_command_line(r#""C:\Program Files\Java\jdk-17\bin\java.exe" -jar x.jar"#),
            vec![
                r#"C:\Program Files\Java\jdk-17\bin\java.exe"#,
                "-jar",
                "x.jar"
            ]
        );
    }

    #[test]
    fn split_command_line_backslash_quote_escape() {
        // 奇数个反斜杠 + 引号 → 字面引号（不切换状态）
        assert_eq!(split_command_line(r#"a\""#), vec![r#"a""#]);
        // 偶数个反斜杠 + 引号 → 半数反斜杠 + 引号开关
        assert_eq!(split_command_line(r#"a\\"b c""#), vec!["a\\b c"]);
    }

    #[test]
    fn split_command_line_empty_args() {
        assert_eq!(split_command_line(r#""""#), vec![""]);
        assert_eq!(split_command_line(r#"a "" b"#), vec!["a", "", "b"]);
    }

    #[test]
    fn split_command_line_whitespace_and_tabs() {
        assert!(split_command_line("").is_empty());
        assert!(split_command_line("   \t  ").is_empty());
        assert_eq!(split_command_line("a\tb  c"), vec!["a", "b", "c"]);
        assert_eq!(split_command_line("\"a b\"\tc"), vec!["a b", "c"]);
        // 引号内的 tab 不切分
        assert_eq!(split_command_line("\"a\tb\" c"), vec!["a\tb", "c"]);
    }
}
