// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! LocalResourcesFactory trait：本地内容管理器工厂（B3）
//!
//! 对应源文件：Services/Expansion/Local/ILocalModsFactory.cs
//! （接口名 `ILocalResourcesFactory`，声明于该文件内，
//! namespace Qomicex.Core.AOT.Services.Expansion.Local）

use crate::api::server::ServerManager;
use crate::error::Error;
use crate::models::expansion::local::{
    DataPackInfo, LevelDatSettings, ModInfo, ResourcePackInfo, SaveInfo, ScreenshotInfo, ShaderInfo,
};
use crate::models::local::LevelInfo;
use async_trait::async_trait;

// 方法映射表：
// - `CreateMods(string gameDir, string version, bool versionSegmented, string apiKey) -> Mods`
//   → `create_mods(&self, game_dir: &str, version: &str, version_segmented: bool, api_key: &str, loader: Option<&str>) -> Box<dyn ModsManager + Send + Sync>`
//   （`loader` 为 Rust 新增参数，源无对应：多端模组把 fabric 与 forge 两套元数据装进同一个
//   jar，解析必须先知道实例跑哪个加载器才知道该信哪一侧，见 mods.rs parse_metadata）
// - `CreateSaves(...) -> Saves` → `create_saves(...) -> Box<dyn SavesManager + Send + Sync>`
// - `CreateResourcepack(...) -> Resourcepack` → `create_resourcepack(...) -> Box<dyn ResourcepackManager + Send + Sync>`
// - `CreateShaders(...) -> Shaders` → `create_shaders(...) -> Box<dyn ShadersManager + Send + Sync>`
// - `CreateScreenshots(...) -> Screenshots` → `create_screenshots(...) -> Box<dyn ScreenshotsManager + Send + Sync>`
// - `CreateDataPacks(...) -> DataPacks` → `create_data_packs(...) -> Box<dyn DataPacksManager + Send + Sync>`
//   （6 个方法参数形态一致，均为同步方法，无 Task → 普通 fn）
// - `CreateServerManager(string gameDir, string version, bool versionSpecific) -> ServerManager`
//   （源：ContentService.CreateServerManager，Services/Options/ServerManager.cs）
//   → `create_server_manager(&self, game_dir: &str, version: &str, version_specific: bool) -> Box<dyn ServerManager + Send + Sync>`
//
// ⚠️ 签名差异（翻译日志 p18 后修订）：源方法第一个参数均为 `gameDir`（`new Mods(gameDir, ...)`），
// 早期 Rust 翻译以工厂持有的 `game_root` 提供该参数 → 签名缺省 game_dir。C# 后端按实例
// 传入 `ResolveGameDir(inst)`，实例可拥有独立 .minecraft 目录，固定 game_root 会导致
// 实例目录 ≠ 全局设置时扫错目录（见主仓 instance_files.rs resolve()）→ 已按源补齐
// `game_dir` 首参，工厂不再持有固定目录。
//
// ⚠️ 占位标注：源方法返回的是 concrete class（Mods/Saves/Resourcepack/Shaders/
// Screenshots/DataPacks，均继承 LocalResourceBase，见 Services/Expansion/Local/），
// 本批按任务规则 3 仅翻译工厂 trait，返回类型以占位 trait 名承接，
// 管理器实现待后续批次翻译（B10）。
// 决策（见翻译日志 p18）：C# 工厂每次调用 `new` 新实例（DefaultLocalResourcesFactory
// 逐次 new）→ Rust 所有权转移 `Box<dyn ...>`；不用 `&dyn`（借用无法持有新创建对象）。

/// 本地内容资源工厂（源：ILocalResourcesFactory）。
/// 按实例游戏目录、版本号、版本分段目录、API Key 创建各类本地内容管理器
/// （Mods/存档/资源包/光影/截图/数据包）。
pub trait LocalResourcesFactory: Send + Sync {
    /// 创建 Mod 管理器（源：CreateMods；`loader` 为 Rust 新增，见文件头映射表）。
    ///
    /// `loader` 决定 jar 元数据解析优先读哪一侧（issue #255）：Forge 系按
    /// `META-INF/mods.toml` → neoforge → fabric.mod.json，其余（Fabric/Quilt/未知）按
    /// `fabric.mod.json` → Forge 系回退。多端模组在同一个 jar 里同时装有两套元数据，
    /// 只按固定顺序取第一个命中的会读到**另一端**的依赖声明（详见 mods.rs parse_metadata）。
    fn create_mods(
        &self,
        game_dir: &str,
        version: &str,
        version_segmented: bool,
        api_key: &str,
        loader: Option<&str>,
    ) -> Box<dyn ModsManager + Send + Sync>;

    /// 兼容入口：下游仍按旧名调用，等价于 [`Self::create_mods`]。
    fn create_mods_with_loader(
        &self,
        game_dir: &str,
        version: &str,
        version_segmented: bool,
        api_key: &str,
        loader: Option<&str>,
    ) -> Box<dyn ModsManager + Send + Sync> {
        self.create_mods(game_dir, version, version_segmented, api_key, loader)
    }

    /// 创建存档管理器（源：CreateSaves）
    fn create_saves(
        &self,
        game_dir: &str,
        version: &str,
        version_segmented: bool,
        api_key: &str,
    ) -> Box<dyn SavesManager + Send + Sync>;

    /// 创建资源包管理器（源：CreateResourcepack）
    fn create_resourcepack(
        &self,
        game_dir: &str,
        version: &str,
        version_segmented: bool,
        api_key: &str,
    ) -> Box<dyn ResourcepackManager + Send + Sync>;

    /// 创建光影管理器（源：CreateShaders）
    fn create_shaders(
        &self,
        game_dir: &str,
        version: &str,
        version_segmented: bool,
        api_key: &str,
    ) -> Box<dyn ShadersManager + Send + Sync>;

    /// 创建截图管理器（源：CreateScreenshots）
    fn create_screenshots(
        &self,
        game_dir: &str,
        version: &str,
        version_segmented: bool,
        api_key: &str,
    ) -> Box<dyn ScreenshotsManager + Send + Sync>;

    /// 创建数据包管理器（源：CreateDataPacks）
    fn create_data_packs(
        &self,
        game_dir: &str,
        version: &str,
        version_segmented: bool,
        api_key: &str,
    ) -> Box<dyn DataPacksManager + Send + Sync>;

    /// 创建服务器管理器（源：ContentService.CreateServerManager(gameDir, version, versionSpecific)；
    /// 后端按实例调用，game_dir 为实例目录）
    fn create_server_manager(
        &self,
        game_dir: &str,
        version: &str,
        version_specific: bool,
    ) -> Box<dyn ServerManager + Send + Sync>;
}

/// Mod 管理器（源：concrete class `Mods`，Services/Expansion/Local/Mods.cs）。
/// 扫描/启用/禁用本地 Mod（B10 定案签名）。

#[async_trait]
pub trait ModsManager: Send + Sync {
    /// 扫描 Mod 列表（源：GetModList，onProgress 进度回调）
    async fn get_mod_list(
        &self,
        on_progress: Option<&mut (dyn FnMut(i32, i32) + Send)>,
    ) -> Result<Vec<ModInfo>, Error>;

    /// 轻量扫描：仅本地扫描 + SHA1，跳过 Modrinth/CurseForge 网络反查。
    /// 用于只需哈希比对的场景（如联机 mods 匹配），避免每个实例数十秒的 API 反查。
    async fn get_mod_list_light(&self) -> Result<Vec<ModInfo>, Error>;

    /// 网络反查补全远程 id（Modrinth SHA1 → project/version id、CurseForge 指纹 → mod/file id）。
    /// 供两段式流程使用：先 light 扫描展示，再按需反查 id（网络失败静默，与 C# catch{} 一致）。
    async fn enrich_mod_ids(&self, mod_infos: &mut [ModInfo]);

    /// 禁用 Mod（源：DisableMod，重命名为 .disabled）
    fn disable_mod(&self, mod_file_path: &str);

    /// 启用 Mod（源：EnableMod，去掉 .disabled 后缀）
    fn enable_mod(&self, mod_file_path: &str);
}

/// 存档管理器（源：concrete class `Saves`，Services/Expansion/Local/Saves.cs）。
/// 存档列表 / 重命名 / 备份（B10 定案签名）+ 存档设置（level.dat NBT，新增功能）。
pub trait SavesManager: Send + Sync {
    /// 扫描存档列表（源：GetSaveList）
    fn get_save_list(&self) -> Vec<SaveInfo>;

    /// 重命名存档（源：RenameSave）
    fn rename_save(&self, save_directory: &str, new_name: &str);

    /// 备份存档（源：BackupSave）
    fn backup_save(&self, save_directory: &str);

    /// 读取存档设置（level.dat `Data` 精选白名单字段）。
    /// 缺失字段取默认值；level.dat 缺失/损坏 → Err。
    fn read_level_dat_settings(&self, save_directory: &str) -> Result<LevelDatSettings, Error>;

    /// 更新存档设置（level.dat NBT 写回）：
    /// 写前自动备份 `level.dat.qomicex.bak`，任一步失败回滚原字节后返回 Err。
    fn update_level_dat_settings(
        &self,
        save_directory: &str,
        settings: &LevelDatSettings,
    ) -> Result<(), Error>;

    /// 从 `level.dat_old` 恢复存档设置（备份当前 level.dat 后覆盖）。
    /// `level.dat_old` 缺失 → Err。
    fn restore_level_dat_from_old(&self, save_directory: &str) -> Result<(), Error>;

    /// 读取存档 `level.dat` 的世界名称与种子（只读，不做写入）。
    /// 文件缺失 / 解压 / 解析失败 → None。
    fn read_level_info(&self, save_directory: &str) -> Option<LevelInfo>;

    /// 复制存档目录（新建目标，不覆盖、不合并）。
    /// 目标已存在（含文件、目录、链接）→ Err；源缺失 / 非目录 → Err；
    /// 复制中途失败会删除本次新建的目标目录。
    fn copy_save(&self, source_directory: &str, dest_directory: &str) -> Result<(), Error>;
}

/// 资源包管理器（源：concrete class `Resourcepack`，Services/Expansion/Local/Resourcepacks.cs）。

#[async_trait]
pub trait ResourcepackManager: Send + Sync {
    /// 扫描资源包列表（源：GetResourcePackList，含 pack.mcmeta 解析）
    async fn get_resource_pack_list(&self) -> Result<Vec<ResourcePackInfo>, Error>;
}

/// 光影管理器（源：concrete class `Shaders`，Services/Expansion/Local/Shaders.cs）。

#[async_trait]
pub trait ShadersManager: Send + Sync {
    /// 扫描光影列表（源：GetShaderList）
    async fn get_shader_list(&self) -> Result<Vec<ShaderInfo>, Error>;
}

/// 截图管理器（源：concrete class `Screenshots`，Services/Expansion/Local/Screenshots.cs）。
pub trait ScreenshotsManager: Send + Sync {
    /// 扫描截图列表（源：GetScreenshotList）
    fn get_screenshot_list(&self) -> Vec<ScreenshotInfo>;
}

/// 数据包管理器（源：concrete class `DataPacks`，Services/Expansion/Local/DataPacks.cs）。

#[async_trait]
pub trait DataPacksManager: Send + Sync {
    /// 扫描数据包列表（源：GetDataPackList）
    async fn get_data_pack_list(&self) -> Result<Vec<DataPackInfo>, Error>;
}
