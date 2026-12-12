// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 文件工具（对应源项目 Utils/FileHelper.cs）

use std::fs;
use std::io::Read;
use std::path::Path;

/// 流式计算文件 SHA1，返回小写十六进制（40 字符）。
///
/// 64KiB 固定缓冲逐块喂 `update`，不把整个文件读进堆：整合包导出/安装校验
/// 要哈希成百上千个 jar，整包读会让峰值内存跟着最大文件线性涨。
pub fn sha1_file_hex(path: &Path) -> std::io::Result<String> {
    use sha1::{Digest, Sha1};

    let mut file = fs::File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }

    let digest = hasher.finalize();
    let mut out = String::with_capacity(40);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

/// 校验文件 SHA1，可选先比较大小（大小已知时避免对错尺寸文件做完整哈希）。
///
/// 期望哈希为空、文件不存在、路径不是普通文件、大小不符或读取失败 → false；
/// 哈希比较忽略大小写。
pub fn validate_file_hash_with_size(
    file_path: &str,
    expected_sha1: &str,
    expected_size: Option<u64>,
) -> bool {
    if expected_sha1.is_empty() {
        return false;
    }

    let path = Path::new(file_path);
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if let Some(expected) = expected_size {
        if meta.len() != expected {
            return false;
        }
    }

    sha1_file_hex(path).is_ok_and(|actual| actual.eq_ignore_ascii_case(expected_sha1))
}

/// 校验文件 SHA1 哈希（对应 FileHelper.ValidateFileHash）
/// 文件不存在或期望哈希为空 → false；计算文件 SHA1（小写十六进制）并与期望值忽略大小写比较
/// 说明：C# 在读取异常时向上抛出异常，Rust 版本将 IO 错误视为校验失败返回 false
pub fn validate_file_hash(file_path: &str, expected_hash: &str) -> bool {
    validate_file_hash_with_size(file_path, expected_hash, None)
}

/// 将文件系统路径字符串的目录分隔符统一为平台分隔符（对应
/// 后端 `install_service.rs::normalize_sep`、`launch::process.rs` 的既有先例）。
///
/// Windows 上 `canonicalize()` 产生的 verbatim 路径（`\\?\` 前缀）中 `/` 不再是
/// 路径分隔符而是普通字符，安装器经 `path_combine` 拼接 Maven 坐标路径时保留的 `/`
/// （如 `libraries\net/minecraftforge/...jar`）会令 `create_dir_all`/`rename`/
/// `std::fs::write` 报 `ERROR_INVALID_NAME (os error 123)`。为规避 verbatim 路径的
/// 特殊语义，且 Windows 上 `/` 与 `\` 等价（verbatim 除外），统一替换为 `\` 无害。
/// 非 Windows（且非 verbatim）平台上无操作。
///
/// ⚠️ 此函数仅用于**本地文件系统路径**，不可用于 URL 构造（URL 必须保留 `/`）。
pub fn normalize_separators(path: &str) -> String {
    #[cfg(windows)]
    {
        path.replace('/', "\\")
    }
    #[cfg(not(windows))]
    {
        path.to_string()
    }
}

/// 格式化目录路径（对应 FileHelper.FormatDirPath）：含空格时用双引号包裹（供命令行参数使用）
pub fn format_dir_path(path: &str) -> String {
    if path.contains(' ') {
        format!("\"{path}\"")
    } else {
        path.to_string()
    }
}

/// 解压 zip 到目标目录（对应 FileHelper.Unzip）
/// 压缩包不存在 → false；自动创建目标目录；覆盖已有文件（对应 ZipFile.ExtractToDirectory 的 overwriteFiles: true）
/// ⚠️ 需要依赖: zip = "2"（zip crate；Cargo.toml 尚未引入）
/// 说明：C# Trace.WriteLine 记录失败日志，Rust 使用 eprintln! 输出到 stderr
pub fn unzip(zip_file_path: &str, target_dir: &str) -> bool {
    if !Path::new(zip_file_path).is_file() {
        return false; // 压缩包不存在
    }

    // 确保目标目录存在
    if let Err(e) = fs::create_dir_all(target_dir) {
        eprintln!("解压失败：{e}");
        return false;
    }

    match extract_zip(zip_file_path, target_dir) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("解压失败：{e}");
            false
        }
    }
}

/// 逐项解压 zip（覆盖已存在文件）
///
/// 加固（issue #12）：
/// - 目标路径经符号链接解析后必须仍在 `target_dir` 内，否则拒绝——`mangled_name()`
///   已过滤 `..`，但挡不住目标目录里预置的、指向外部的符号链接；
/// - 按目标盘剩余空间约束解压总量，避免高压缩比条目把盘写满。
fn extract_zip(zip_file_path: &str, target_dir: &str) -> zip::result::ZipResult<()> {
    let file = fs::File::open(zip_file_path).map_err(zip::result::ZipError::Io)?;
    let mut archive = zip::ZipArchive::new(file)?;

    let root = Path::new(target_dir);
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    // 预算探测失败时仍保留单条目上限，不放弃全部限制
    let mut budget = crate::services::installers::modpacks::ExtractBudget::for_target(&root);

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        // zip 9：`mangled_name()` 返回 `ZipResult<PathBuf>`（8 之前直接是 PathBuf）
        let out_path = root.join(entry.mangled_name()?);

        // 符号链接防护：**总是**校验。不能只在 out_path.exists() 时校验——叶子不存在、
        // 但父目录是指向根外的链接时 exists() 为 false，随后 create_dir_all 仍会跟着
        // 链接写出去（评审 sourcery 指出）。
        if !crate::services::installers::modpacks::resolves_within_root(&root, &out_path) {
            return Err(zip::result::ZipError::Io(std::io::Error::other(format!(
                "解压目标越过根目录（疑似符号链接）：{}",
                out_path.display()
            ))));
        }

        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(zip::result::ZipError::Io)?;
        } else {
            let declared = entry.size();
            match budget.as_mut() {
                Some(b) => b
                    .reserve(declared)
                    .map_err(|msg| zip::result::ZipError::Io(std::io::Error::other(msg)))?,
                // 探测失败：仍按单条目上限卡，至少不会因单条巨文件写满盘
                None => crate::services::installers::modpacks::check_single_entry_limit(declared)
                    .map_err(|msg| zip::result::ZipError::Io(std::io::Error::other(msg)))?,
            }
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(zip::result::ZipError::Io)?;
            }
            let mut out = fs::File::create(&out_path).map_err(zip::result::ZipError::Io)?;
            let mut limited = std::io::Read::take(&mut entry, declared.saturating_add(1));
            let copied =
                std::io::copy(&mut limited, &mut out).map_err(zip::result::ZipError::Io)?;
            // 实写量超过声明量 → zip 头撒谎，判失败（不能默默当成功）
            if copied > declared {
                return Err(zip::result::ZipError::Io(std::io::Error::other(format!(
                    "条目实际解压 {copied} 字节，超过声明 {declared} 字节"
                ))));
            }
        }
    }
    Ok(())
}

/// 删除指定目录中除特定后缀外的所有文件（对应 FileHelper.DeleteExcept）
/// （注意：操作有风险，需确保路径正确）
/// 目录不存在 → false；递归清理子目录，子目录清空后删除；文件扩展名（忽略大小写）与
/// keep_suffix 不同则删除。C# 的 Path.GetExtension 含前导点（如 ".jar"），此处保持一致。
/// 说明：C# 在 IO 失败时向上抛异常，Rust 版本记录 stderr 并返回 false
pub fn delete_except(folder_path: &str, keep_suffix: &str) -> bool {
    let dir = match fs::read_dir(folder_path) {
        Ok(d) => d,
        Err(_) => return false,
    };

    for entry in dir {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                eprintln!("删除失败：{e}");
                return false;
            }
        };
        let item_path = entry.path();

        if item_path.is_dir() {
            // 递归清理子目录
            if !delete_except(item_path.to_str().unwrap_or_default(), keep_suffix) {
                return false;
            }
            // 若子目录为空则删除
            let is_empty = item_path
                .read_dir()
                .map(|mut d| d.next().is_none())
                .unwrap_or(false);
            if is_empty {
                if let Err(e) = fs::remove_dir(&item_path) {
                    eprintln!("删除失败：{e}");
                    return false;
                }
            }
        } else {
            // 若文件后缀不是需要保留的，则删除
            let ext = item_path
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            if !ext.eq_ignore_ascii_case(keep_suffix) {
                if let Err(e) = fs::remove_file(&item_path) {
                    eprintln!("删除失败：{e}");
                    return false;
                }
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn temp_path(name: &str) -> std::path::PathBuf {
        let dir = crate::util::platform::get_temp_dir()
            .join(format!("qomicex-file-helper-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sha1_file_hex_matches_known_digests() {
        let dir = temp_path("sha1");
        let file = dir.join("a.bin");
        let mut f = fs::File::create(&file).unwrap();
        f.write_all(b"hello").unwrap();
        f.sync_all().unwrap();
        assert_eq!(
            sha1_file_hex(&file).unwrap(),
            "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d"
        );

        let empty = dir.join("empty.bin");
        fs::File::create(&empty).unwrap();
        assert_eq!(
            sha1_file_hex(&empty).unwrap(),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );

        assert!(sha1_file_hex(&dir.join("missing.bin")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_file_hash_with_size_checks_size_and_digest() {
        let dir = temp_path("validate");
        let file = dir.join("a.bin");
        fs::write(&file, b"hello").unwrap();
        let path = file.to_string_lossy();
        let sha1 = "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d";

        assert!(validate_file_hash_with_size(&path, sha1, None));
        assert!(validate_file_hash_with_size(&path, sha1, Some(5)));
        assert!(validate_file_hash_with_size(
            &path,
            &sha1.to_uppercase(),
            Some(5)
        ));

        assert!(!validate_file_hash_with_size(&path, sha1, Some(6)));
        assert!(!validate_file_hash_with_size(
            &path,
            "0000000000000000000000000000000000000000",
            None
        ));
        assert!(!validate_file_hash_with_size(&path, "", None));
        assert!(!validate_file_hash_with_size(
            &dir.join("missing.bin").to_string_lossy(),
            sha1,
            None
        ));
        assert!(!validate_file_hash(&path, "deadbeef"));
        assert!(validate_file_hash(&path, sha1));
        let _ = fs::remove_dir_all(&dir);
    }
}
