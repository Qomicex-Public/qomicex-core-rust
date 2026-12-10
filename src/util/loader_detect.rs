// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 加载器探测（纯无状态解析，供 trait 与 JNI 共用）。
//!
//! 语义来自后端 `neckend` 的 `detect_loaders`（逐条对齐 C# `DefaultVersionLocator.GetModloaderType`
//! 并补 inheritsFrom 猜测）：
//! - libraries：OptiFine / LiteLoader / Cleanroom / 老版 Forge（`parts[1]=="forge"`）/
//!   新版 Forge（`fmlloader`）/ NeoForge（`neoforge`）/ Babric / Fabric（含 LegacyFabric）/ Quilt
//! - arguments：`--fml.neoForgeVersion` / `--fml.forgeVersion` 的下一个参数值
//! - mainClass 精确匹配（Vanilla / Quilt / NeoForge / Fabric / Forge / Cleanroom）
//! - launchwrapper 且无其它 loader → Vanilla
//! - 兜底：inheritsFrom 按 id 猜测 → 仍空则 Unknown
//!
//! NeoForge 1.20.1（47.x）沿用 Forge 的 `--fml.forgeVersion` 与 `net.neoforged:forge` 坐标，
//! 需靠 `net.neoforged.fancymodloader:` 库区分：命中时这些 Forge 形态归 NeoForge。

use serde_json::Value;

use crate::models::local::{ModloaderInfo, ModloaderType};

/// 提取加载器版本：`split('-')` 恰好 2 段取后段，否则原样
/// （如 `1.12.2-14.23.5.2860` → `14.23.5.2860`；`21.1.233` → `21.1.233`）。
fn extract_loader_version(raw: &str) -> String {
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() == 2 {
        parts[1].to_string()
    } else {
        raw.to_string()
    }
}

fn has_loader(types: &[ModloaderInfo], r#type: ModloaderType) -> bool {
    types.iter().any(|t| t.r#type == r#type)
}

fn push_unique(types: &mut Vec<ModloaderInfo>, r#type: ModloaderType, version: String) {
    if !has_loader(types, r#type) {
        types.push(ModloaderInfo { r#type, version });
    }
}

/// 从已展开的 libraries / arguments.game 判定加载器。
pub fn detect_loaders(
    library_names: &[String],
    main_class: &str,
    id: &str,
    inherits_from: Option<&str>,
    game_arguments: &[String],
) -> Vec<ModloaderInfo> {
    let mut types: Vec<ModloaderInfo> = Vec::new();
    // NeoForge 1.20.1（47.x）沿用 Forge 的坐标与 `--fml.forgeVersion`，
    // 只能靠 fancymodloader 库区分；真 Forge 不含该库。
    let has_fancymodloader = library_names.iter().any(|name| {
        name.to_lowercase()
            .starts_with("net.neoforged.fancymodloader:")
    });
    let forge_type = if has_fancymodloader {
        ModloaderType::NeoForge
    } else {
        ModloaderType::Forge
    };

    // ── 1. libraries ──
    for name in library_names {
        if name.is_empty() {
            continue;
        }
        let lower = name.to_lowercase();
        let parts: Vec<&str> = name.split(':').collect();
        if parts.len() < 3 {
            continue;
        }

        if lower.contains("optifine") && parts[1].eq_ignore_ascii_case("optifine") {
            push_unique(
                &mut types,
                ModloaderType::OptiFine,
                extract_loader_version(parts[2]),
            );
        }
        if lower.contains("liteloader") && parts[1].eq_ignore_ascii_case("liteloader") {
            push_unique(
                &mut types,
                ModloaderType::LiteLoader,
                extract_loader_version(parts[2]),
            );
        }
        if lower.contains("cleanroom") && parts[1].to_lowercase().contains("cleanroom") {
            push_unique(
                &mut types,
                ModloaderType::Cleanroom,
                extract_loader_version(parts[2]),
            );
        }
        // 老版 Forge（≤1.12.2）：`net.minecraftforge:forge:1.12.2-14.23.5.2860`
        if lower.contains("forge") && parts[1].eq_ignore_ascii_case("forge") {
            push_unique(&mut types, forge_type, extract_loader_version(parts[2]));
        }
        // 新版 Forge（1.13+）：`net.minecraftforge:fmlloader:1.20.1-47.2.0`
        if lower.contains("minecraftforge") && parts[1].eq_ignore_ascii_case("fmlloader") {
            push_unique(&mut types, forge_type, extract_loader_version(parts[2]));
        }
        // NeoForge：`net.neoforged:neoforge:{ver}` 库形态
        if lower.contains("neoforge") && parts[1].eq_ignore_ascii_case("neoforge") {
            push_unique(
                &mut types,
                ModloaderType::NeoForge,
                extract_loader_version(parts[2]),
            );
        }
        if lower.contains("babric") && parts[0].eq_ignore_ascii_case("babric") {
            push_unique(&mut types, ModloaderType::Babric, "Unknown".to_string());
        }
        if lower.contains("fabric")
            && !has_loader(&types, ModloaderType::Babric)
            && (parts[1].eq_ignore_ascii_case("fabric")
                || parts[1].eq_ignore_ascii_case("fabric-loader"))
        {
            if parts[0].to_lowercase().contains("legacyfabric") {
                push_unique(
                    &mut types,
                    ModloaderType::LegacyFabric,
                    parts[2].to_string(),
                );
            } else {
                push_unique(&mut types, ModloaderType::Fabric, parts[2].to_string());
            }
        }
        if lower.contains("quilt")
            && (parts[1].eq_ignore_ascii_case("quilt")
                || parts[1].eq_ignore_ascii_case("quilt-loader"))
        {
            push_unique(&mut types, ModloaderType::Quilt, parts[2].to_string());
        }
    }

    // ── 2. arguments ──
    let mut prev: Option<&str> = None;
    for s in game_arguments {
        if prev == Some("--fml.neoForgeVersion") && !s.starts_with("--") {
            push_unique(&mut types, ModloaderType::NeoForge, s.clone());
            break;
        }
        if prev == Some("--fml.forgeVersion") && !s.starts_with("--") {
            push_unique(&mut types, forge_type, s.clone());
        }
        prev = Some(s);
    }

    // ── 3. mainClass 精确匹配 ──
    let mc = main_class.to_lowercase();
    if mc == "net.minecraft.client.main.main" {
        return vec![ModloaderInfo {
            r#type: ModloaderType::Vanilla,
            version: String::new(),
        }];
    }
    if mc == "org.quiltmc.loader.impl.launch.knot.knotclient" {
        push_unique(&mut types, ModloaderType::Quilt, String::new());
    }
    if mc == "cpw.mods.bootstraplauncher.bootstraplauncher"
        && !has_loader(&types, ModloaderType::NeoForge)
        && !has_loader(&types, ModloaderType::Forge)
    {
        push_unique(&mut types, ModloaderType::NeoForge, String::new());
    }
    if mc == "net.fabricmc.loader.impl.launch.knot.knotclient"
        && !has_loader(&types, ModloaderType::Fabric)
        && !has_loader(&types, ModloaderType::Babric)
    {
        push_unique(&mut types, ModloaderType::Fabric, String::new());
    }
    if mc == "net.minecraftforge.bootstrap.bootstraplauncher" {
        push_unique(&mut types, ModloaderType::Forge, String::new());
    }
    if mc == "top.outlands.foundation.boot.foundation" {
        push_unique(&mut types, ModloaderType::Cleanroom, String::new());
    }

    // ── 4. 老版原版（≤1.12.2）：launchwrapper 且无任何 loader → Vanilla ──
    if mc == "net.minecraft.launchwrapper.launch" && types.is_empty() {
        return vec![ModloaderInfo {
            r#type: ModloaderType::Vanilla,
            version: String::new(),
        }];
    }

    // ── 5. 兜底：inheritsFrom 按 id 猜测 → 仍空则 Unknown ──
    if types.is_empty() && inherits_from.is_some_and(|inherits| inherits != id) {
        let lower_id = id.to_lowercase();
        let guess = if lower_id.contains("-forge-") {
            Some(ModloaderType::Forge)
        } else if lower_id.contains("-fabric-") {
            Some(ModloaderType::Fabric)
        } else if lower_id.contains("-quilt-") {
            Some(ModloaderType::Quilt)
        } else if lower_id.contains("-neoforge-") {
            Some(ModloaderType::NeoForge)
        } else if lower_id.contains("-cleanroom") {
            Some(ModloaderType::Cleanroom)
        } else if lower_id.contains("-legacyfabric-") {
            Some(ModloaderType::LegacyFabric)
        } else if lower_id.contains("-babric-") {
            Some(ModloaderType::Babric)
        } else {
            None
        };
        if let Some(g) = guess {
            types.push(ModloaderInfo {
                r#type: g,
                version: id.to_string(),
            });
        }
    }
    if types.is_empty() {
        push_unique(&mut types, ModloaderType::Unknown, "Unknown".to_string());
    }

    types
}

/// 直接从版本 JSON 判定加载器。
pub fn detect_loaders_from_json(root: &Value) -> Vec<ModloaderInfo> {
    let library_names: Vec<String> = root
        .get("libraries")
        .and_then(|v| v.as_array())
        .map(|libs| {
            libs.iter()
                .filter_map(|lib| lib.get("name").and_then(|v| v.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let game_arguments: Vec<String> = root
        .pointer("/arguments/game")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let main_class = root.get("mainClass").and_then(|v| v.as_str()).unwrap_or("");
    let id = root.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let inherits_from = root.get("inheritsFrom").and_then(|v| v.as_str());

    detect_loaders(
        &library_names,
        main_class,
        id,
        inherits_from,
        &game_arguments,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(libs: &[&str]) -> Vec<String> {
        libs.iter().map(|s| s.to_string()).collect()
    }

    fn detect(libs: &[&str], main_class: &str, args: &[&str]) -> Vec<ModloaderInfo> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        detect_loaders(&names(libs), main_class, "test", None, &args)
    }

    fn pairs(loaders: &[ModloaderInfo]) -> Vec<(String, String)> {
        loaders
            .iter()
            .map(|m| (m.r#type.as_str().to_string(), m.version.clone()))
            .collect()
    }

    fn one(r#type: ModloaderType, version: &str) -> Vec<(String, String)> {
        vec![(r#type.as_str().to_string(), version.to_string())]
    }

    #[test]
    fn neoforge_1_20_1_fancymodloader_is_neoforge() {
        let got = detect(
            &[
                "net.neoforged.fancymodloader:loader:47.2.2",
                "net.neoforged:forge:1.20.1-47.1.106",
                "net.minecraftforge:fmlloader:1.20.1-47.1.106",
            ],
            "cpw.mods.bootstraplauncher.BootstrapLauncher",
            &["--fml.forgeVersion", "47.1.106"],
        );
        assert_eq!(pairs(&got), one(ModloaderType::NeoForge, "47.1.106"));
    }

    #[test]
    fn neoforge_1_20_1_47_1_5_is_neoforge() {
        let got = detect(
            &[
                "net.neoforged.fancymodloader:loader:47.1.5",
                "net.neoforged:forge:1.20.1-47.1.5",
            ],
            "cpw.mods.bootstraplauncher.BootstrapLauncher",
            &["--fml.forgeVersion", "47.1.5"],
        );
        assert_eq!(pairs(&got), one(ModloaderType::NeoForge, "47.1.5"));
    }

    #[test]
    fn neoforge_21_1_uses_neoforge_version_arg() {
        let got = detect(
            &[
                "net.neoforged:neoforge:21.1.233",
                "net.neoforged.fancymodloader:loader:4.0.44",
            ],
            "cpw.mods.bootstraplauncher.BootstrapLauncher",
            &["--fml.neoForgeVersion", "21.1.233"],
        );
        assert_eq!(pairs(&got), one(ModloaderType::NeoForge, "21.1.233"));
    }

    #[test]
    fn forge_1_20_1_stays_forge() {
        let got = detect(
            &["net.minecraftforge:fmlloader:1.20.1-47.3.0"],
            "cpw.mods.bootstraplauncher.BootstrapLauncher",
            &["--fml.forgeVersion", "47.3.0"],
        );
        assert_eq!(pairs(&got), one(ModloaderType::Forge, "47.3.0"));
    }

    #[test]
    fn forge_1_20_2_from_fmlloader_library() {
        let got = detect(
            &["net.minecraftforge:fmlloader:1.20.2-48.1.0"],
            "net.minecraftforge.bootstrap.BootstrapLauncher",
            &[],
        );
        assert_eq!(pairs(&got), one(ModloaderType::Forge, "48.1.0"));
    }

    #[test]
    fn forge_1_12_2_legacy_coordinate() {
        let got = detect(
            &["net.minecraftforge:forge:1.12.2-14.23.5.2860"],
            "net.minecraft.launchwrapper.Launch",
            &[],
        );
        assert_eq!(pairs(&got), one(ModloaderType::Forge, "14.23.5.2860"));
    }

    #[test]
    fn fabric_loader() {
        let got = detect(
            &["net.fabricmc:fabric-loader:0.15.11"],
            "net.fabricmc.loader.impl.launch.knot.KnotClient",
            &[],
        );
        assert_eq!(pairs(&got), one(ModloaderType::Fabric, "0.15.11"));
    }

    #[test]
    fn quilt_loader() {
        let got = detect(
            &["org.quiltmc:quilt-loader:0.24.0"],
            "org.quiltmc.loader.impl.launch.knot.KnotClient",
            &[],
        );
        assert_eq!(pairs(&got), one(ModloaderType::Quilt, "0.24.0"));
    }

    #[test]
    fn optifine_library() {
        let got = detect(&["optifine:OptiFine:1.20.1_HD_U_I6"], "", &[]);
        assert_eq!(pairs(&got), one(ModloaderType::OptiFine, "1.20.1_HD_U_I6"));
    }

    #[test]
    fn cleanroom_foundation() {
        let got = detect(&["top.outlands:cleanroom:0.4.3"], "", &[]);
        assert_eq!(pairs(&got), one(ModloaderType::Cleanroom, "0.4.3"));
    }

    #[test]
    fn vanilla_main_class() {
        let got = detect(&[], "net.minecraft.client.main.Main", &[]);
        assert_eq!(pairs(&got), one(ModloaderType::Vanilla, ""));
    }

    #[test]
    fn unknown_without_signals() {
        let got = detect(&[], "", &[]);
        assert_eq!(pairs(&got), one(ModloaderType::Unknown, "Unknown"));
    }

    #[test]
    fn from_json_reads_libraries_arguments_and_main_class() {
        let root: Value = serde_json::from_str(
            r#"{
                "id": "1.20.1-neoforge-47.1.106",
                "inheritsFrom": "1.20.1",
                "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
                "libraries": [
                    {"name": "net.neoforged.fancymodloader:loader:47.2.2"},
                    {"name": "net.neoforged:forge:1.20.1-47.1.106"}
                ],
                "arguments": {"game": ["--fml.forgeVersion", "47.1.106"]}
            }"#,
        )
        .unwrap();
        let got = detect_loaders_from_json(&root);
        assert_eq!(pairs(&got), one(ModloaderType::NeoForge, "47.1.106"));
    }
}
