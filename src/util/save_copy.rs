// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 存档目录复制（纯文件操作，不覆盖、不合并，失败回滚）。

use std::path::Path;

/// 把 `source_dir` 递归复制到 `dest_dir`（新建目录，不覆盖、不合并）。
///
/// 目标已存在（含文件、目录、符号链接）→ `AlreadyExists`；源不存在 / 非目录 →
/// `NotFound`。复制中途任一文件失败 → 删除本次新建的 `dest_dir` 后返回错误，
/// 源目录不受影响（部分复制不能留在存档目录里被当成存档）。
///
/// 源树内出现符号链接或 Windows junction / mount point → `InvalidInput`：
/// 跟随链接会复制到存档外，也可能形成递归循环，因此不跟随、不复制。
pub fn copy_save(source_dir: &Path, dest_dir: &Path) -> std::io::Result<()> {
    if dest_dir.symlink_metadata().is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("destination already exists: {}", dest_dir.display()),
        ));
    }
    if !source_dir.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("save directory not found: {}", source_dir.display()),
        ));
    }
    std::fs::create_dir(dest_dir)?;
    if let Err(e) = copy_tree(source_dir, dest_dir) {
        // 回滚只删本次新建的目录（目标不存在已在上方拦住，不会误删用户数据）
        let _ = std::fs::remove_dir_all(dest_dir);
        return Err(e);
    }
    Ok(())
}

fn copy_tree(source_dir: &Path, dest_dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(source_dir)? {
        let entry = entry?;
        let from = entry.path();
        // symlink_metadata 不跟随：is_dir/metadata 会跟进链接，导致复制到存档外或循环
        let meta = std::fs::symlink_metadata(&from)?;
        if is_link_or_junction(&meta) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "symbolic link or junction is not supported in save: {}",
                    from.display()
                ),
            ));
        }
        if meta.is_dir() {
            let to = dest_dir.join(entry.file_name());
            std::fs::create_dir(&to)?;
            copy_tree(&from, &to)?;
        } else {
            std::fs::copy(&from, dest_dir.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Windows 的 junction / mount point 不是 `is_symlink()`（Rust 只认 symlink 标签），
/// 但同样是重解析点；不排除就会递归进存档外。Unix 上只需看 symlink 位。
fn is_link_or_junction(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qomicex-save-copy-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copy_save_copies_tree() {
        let root = temp_root("ok");
        let src = root.join("World");
        std::fs::create_dir_all(src.join("region")).unwrap();
        std::fs::write(src.join("level.dat"), b"level").unwrap();
        std::fs::write(src.join("region").join("r.0.0.mca"), b"chunk").unwrap();

        let dest = root.join("World Copy");
        copy_save(&src, &dest).unwrap();

        assert_eq!(std::fs::read(dest.join("level.dat")).unwrap(), b"level");
        assert_eq!(
            std::fs::read(dest.join("region").join("r.0.0.mca")).unwrap(),
            b"chunk"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_save_rejects_existing_destination_without_merging() {
        let root = temp_root("exists");
        let src = root.join("World");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("level.dat"), b"src").unwrap();
        let dest = root.join("Copy");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("level.dat"), b"keep").unwrap();

        let err = copy_save(&src, &dest).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(dest.join("level.dat")).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_save_missing_source_is_not_found() {
        let root = temp_root("missing");
        let dest = root.join("Copy");

        let err = copy_save(&root.join("World"), &dest).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(!dest.exists(), "源缺失时不应留下目标目录");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 复制中途失败必须回滚本次新建的目录，且源目录保持原样。
    #[test]
    fn copy_save_rolls_back_on_partial_copy() {
        let root = temp_root("rollback");
        let src = root.join("World");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("level.dat"), b"level").unwrap();
        let dest = root.join("Copy");

        let err = {
            // Windows：独占打开源文件 → 复制读不到（sharing violation）
            #[cfg(windows)]
            let _lock = {
                use std::os::windows::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(src.join("level.dat"))
                    .unwrap()
            };
            // Unix：源树含悬空符号链接 → 链接检查返回 InvalidInput（root 下同样成立）
            #[cfg(unix)]
            std::os::unix::fs::symlink(root.join("missing"), src.join("dangling")).unwrap();

            copy_save(&src, &dest).unwrap_err()
        };

        // Windows sharing violation (ERROR_SHARING_VIOLATION)；Unix 悬空链接被链接检查拦下
        #[cfg(windows)]
        assert_eq!(err.raw_os_error(), Some(32));
        #[cfg(unix)]
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!dest.exists(), "失败后应删除本次新建的目标目录");
        assert_eq!(std::fs::read(src.join("level.dat")).unwrap(), b"level");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 存档里的符号链接（指向目录或文件）必须拒绝：跟随会复制到存档外，也可能循环。
    ///
    /// 只在 Unix 跑：Windows 建 symlink 需要开发者模式或管理员权限，CI 不保证。
    #[cfg(unix)]
    #[test]
    fn copy_save_rejects_symlinks_in_source() {
        for to_dir in [true, false] {
            let root = temp_root(if to_dir { "link-dir" } else { "link-file" });
            let src = root.join("World");
            std::fs::create_dir_all(src.join("region")).unwrap();
            std::fs::write(src.join("level.dat"), b"level").unwrap();
            let target = if to_dir {
                src.join("region")
            } else {
                src.join("level.dat")
            };
            std::os::unix::fs::symlink(&target, src.join("link")).unwrap();
            assert!(src.join("link").exists());

            let dest = root.join("Copy");
            let err = copy_save(&src, &dest).unwrap_err();

            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(!dest.exists(), "拒绝链接后不应留下目标目录");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// Windows junction 不满足 `is_symlink()`，只能靠重解析点属性识别；
    /// `mklink /J` 不需要管理员权限，创建失败（非 NTFS 等）则跳过。
    #[cfg(windows)]
    #[test]
    fn copy_save_rejects_junction_in_source() {
        let root = temp_root("junction");
        let src = root.join("World");
        std::fs::create_dir_all(src.join("region")).unwrap();
        std::fs::write(src.join("level.dat"), b"level").unwrap();
        let created = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(src.join("link"))
            .arg(src.join("region"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !created {
            eprintln!("skip: 当前文件系统不支持 junction");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        let dest = root.join("Copy");
        let err = copy_save(&src, &dest).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!dest.exists(), "拒绝 junction 后不应留下目标目录");
        let _ = std::fs::remove_dir_all(&root);
    }
}
