// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 存档 `level.dat` 只读解析：世界名称与种子。
//!
//! 写入逻辑在 `services/local/level_dat.rs`（备份、回滚、白名单更新）。

use std::path::Path;

use crate::models::local::LevelInfo;
use crate::util::nbt_full::{self, NbtCompound, NbtValue};

/// 读取 level.dat 的世界名称与种子（不做写入）。
///
/// 文件缺失 / 解压 / 解析失败 → `None`；`Data` 缺失 → 两个字段都为 `None`。
/// 种子优先 `Data.WorldGenSettings.seed`，回退 `Data.RandomSeed`（旧格式）；
/// 两者都接受 Byte/Short/Int/Long（旧存档的种子不一定是 Long）。
pub fn read_level_info(level_dat: &Path) -> Option<LevelInfo> {
    let bytes = std::fs::read(level_dat).ok()?;
    let root = nbt_full::read(&bytes).ok()?;
    let data = match root.get("Data") {
        Some(NbtValue::Compound(data)) => data,
        _ => return Some(LevelInfo::default()),
    };
    let seed = match data.get("WorldGenSettings") {
        Some(NbtValue::Compound(w)) => get_any_int(w, "seed"),
        _ => None,
    }
    .or_else(|| get_any_int(data, "RandomSeed"));
    Some(LevelInfo {
        name: get_string(data, "LevelName"),
        seed,
    })
}

fn get_string(data: &NbtCompound, name: &str) -> Option<String> {
    match data.get(name) {
        Some(NbtValue::String(v)) => Some(v.clone()),
        _ => None,
    }
}

/// 读取任意整数标签（Byte/Short/Int/Long）并无损转 i64。
/// `NbtValue::Byte` 存原始字节，按源解析器的 i8 语义符号扩展。
fn get_any_int(data: &NbtCompound, name: &str) -> Option<i64> {
    match data.get(name) {
        Some(NbtValue::Byte(v)) => Some(*v as i8 as i64),
        Some(NbtValue::Short(v)) => Some(*v as i64),
        Some(NbtValue::Int(v)) => Some(*v as i64),
        Some(NbtValue::Long(v)) => Some(*v),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::nbt_full as nbt;

    fn temp_save_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("qomicex_level_info_test_{}", std::process::id()))
            .join(name);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_level_dat(name: &str, data: NbtCompound) -> std::path::PathBuf {
        let dir = temp_save_dir(name);
        let mut root = NbtCompound::new();
        root.insert("Data".to_string(), NbtValue::Compound(data));
        std::fs::write(dir.join("level.dat"), nbt::write_gzip(&root).unwrap()).unwrap();
        dir
    }

    #[test]
    fn read_level_info_name_and_worldgen_seed() {
        let mut data = NbtCompound::new();
        data.insert(
            "LevelName".to_string(),
            NbtValue::String("Info World".to_string()),
        );
        data.insert("RandomSeed".to_string(), NbtValue::Long(1));
        let mut wgs = NbtCompound::new();
        wgs.insert("seed".to_string(), NbtValue::Long(-42));
        data.insert("WorldGenSettings".to_string(), NbtValue::Compound(wgs));
        let dir = write_level_dat("info_wgs", data);

        let info = read_level_info(&dir.join("level.dat")).expect("应读到 level.dat");
        assert_eq!(info.name.as_deref(), Some("Info World"));
        assert_eq!(info.seed, Some(-42));
        cleanup(&dir);
    }

    #[test]
    fn read_level_info_falls_back_to_random_seed() {
        let mut data = NbtCompound::new();
        data.insert(
            "LevelName".to_string(),
            NbtValue::String("Old World".to_string()),
        );
        data.insert("RandomSeed".to_string(), NbtValue::Long(987_654_321));
        let dir = write_level_dat("info_random_seed", data);

        let info = read_level_info(&dir.join("level.dat")).expect("应读到 level.dat");
        assert_eq!(info.name.as_deref(), Some("Old World"));
        assert_eq!(info.seed, Some(987_654_321));
        cleanup(&dir);
    }

    #[test]
    fn read_level_info_accepts_int_seed_types() {
        // WorldGenSettings.seed 为 Int 时仍优于 Long 的 RandomSeed
        let mut data = NbtCompound::new();
        let mut wgs = NbtCompound::new();
        wgs.insert("seed".to_string(), NbtValue::Int(-9000));
        data.insert("WorldGenSettings".to_string(), NbtValue::Compound(wgs));
        data.insert("RandomSeed".to_string(), NbtValue::Long(111));
        let dir = write_level_dat("info_int_wgs_seed", data);
        assert_eq!(
            read_level_info(&dir.join("level.dat")).and_then(|i| i.seed),
            Some(-9000)
        );
        cleanup(&dir);

        // 只有 Int 的 RandomSeed
        let mut data = NbtCompound::new();
        data.insert("RandomSeed".to_string(), NbtValue::Int(7));
        let dir = write_level_dat("info_int_random_seed", data);
        assert_eq!(
            read_level_info(&dir.join("level.dat")).and_then(|i| i.seed),
            Some(7)
        );
        cleanup(&dir);
    }

    /// Data 之下嵌套 `depth` 层 Compound
    fn nested_data(depth: usize) -> NbtCompound {
        let mut node = NbtCompound::new();
        node.insert("marker".to_string(), NbtValue::String("leaf".to_string()));
        for _ in 0..depth {
            let mut outer = NbtCompound::new();
            outer.insert("child".to_string(), NbtValue::Compound(node));
            node = outer;
        }
        let mut data = NbtCompound::new();
        data.insert("root".to_string(), NbtValue::Compound(node));
        data
    }

    #[test]
    fn read_level_info_rejects_too_deep_nbt() {
        let dir = write_level_dat("info_deep", nested_data(65));
        let bytes = std::fs::read(dir.join("level.dat")).unwrap();
        assert!(matches!(nbt::read(&bytes), Err(nbt::NbtError::TooDeep(_))));
        assert!(read_level_info(&dir.join("level.dat")).is_none());
        cleanup(&dir);

        let dir = write_level_dat("info_shallow", nested_data(5));
        assert!(read_level_info(&dir.join("level.dat")).is_some());
        cleanup(&dir);
    }

    #[test]
    fn read_level_info_missing_fields_are_none() {
        let dir = write_level_dat("info_missing_fields", NbtCompound::new());
        let info = read_level_info(&dir.join("level.dat")).expect("应读到 level.dat");
        assert_eq!(info.name, None);
        assert_eq!(info.seed, None);
        cleanup(&dir);
    }

    #[test]
    fn read_level_info_missing_or_corrupt_file_is_none() {
        let dir = temp_save_dir("info_missing_file");
        assert!(read_level_info(&dir.join("level.dat")).is_none());
        cleanup(&dir);

        let dir = temp_save_dir("info_corrupt_file");
        std::fs::write(dir.join("level.dat"), b"not gzip").unwrap();
        assert!(read_level_info(&dir.join("level.dat")).is_none());
        cleanup(&dir);
    }
}
