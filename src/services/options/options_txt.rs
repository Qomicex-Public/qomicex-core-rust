// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! options.txt 读写 + 版本可用性过滤（B12，对应 OptionsProvider.cs）
//!
//! 对应源文件：Services/Options/OptionsProvider.cs（namespace Qomicex.Core.AOT.Services.Options，
//! 316 行）；契约 trait：crate::api::options::OptionsProvider（13 方法，全同步 → 无 async_trait，
//! B4 定案"options.rs 纯同步无需"）。
//!
//! 语义要点：
//! - options.txt 逐字格式：空行/纯空白行跳过、`#` 注释行跳过；分隔符取行内**最早出现**的
//!   `:` 或 `=`（后端 `services/options.rs` 同语义；值里可含 `=`，如
//!   `resourcePacks:["a=b.zip"]`），键取分隔符前、值取分隔符后，两侧 Trim；
//!   无分隔符的行跳过。写回**恒为 `key:value` 冒号 + `\n`**（源 WriteLine），UTF-8 无 BOM。
//! - 写回顺序保真：源 Dictionary 迭代序 == 插入序 → 内部以 `Vec<(String, String)>` 有序快照
//!   （已存在 key 原位替换、新 key 追加，同 .NET Dictionary 语义），SetOption→Save 往返
//!   保持文件行序；契约 `load()` 返回的 GameOptionsSnapshot 再转为 HashMap（模型已定案）。
//! - 版本可用性：与后端 `services/options.rs` 同语义的**离线版本号比较**——
//!   introducedVersion 空白 → 可用；任一侧无法按 `.` 分段解析为整数 → 可用；
//!   否则补齐到同长度（尾部补 0）后逐段比较，`current >= introduced` → 可用
//!   （`1.13 == 1.13.0`）。不读 manifest、不比发布日期。
//! - 多语言描述：descriptions.json 为 `HashMap<String, HashMap<String, String>>`（外层语言键、
//!   内层选项名键，外层键**大小写敏感**——源 `?? new Dictionary(OrdinalIgnoreCase)` 仅作用于
//!   反序列化得 null 时的回退空字典，行为上空字典无差异）；回退链 language → "en-US" →
//!   "(无描述)"，每级需命中且非空白（IsNullOrWhiteSpace）。
//! - ValueKind：当前值是 JSON 数组 → "List"；否则按 validValues 推断 Boolean（"true,false"/
//!   "false,true"，忽略大小写）→ Range（`数字 [-–] 数字`）→ Enum（含逗号）→ Text。
//! - 无效 JSON：源 JsonDocument.Parse/JsonSerializer.Deserialize 抛异常 → panic!；
//!   options.txt 读取失败（IO/非 UTF-8）→ `Err(Error::Params)`（不 panic、不降级为空配置）；
//!   JSON 字面 `null` 源回退空字典/空列表（`?? new ...`）→ 反序列化为 Option + unwrap_or_default。
//!
//! ⚠️ 差异/UNMAPPED 详见翻译日志（b12-logs/p54-options.md）：
//! - Rust `str::lines()` 不识别裸 `\r` 分隔行（.NET ReadAllLines 识别）；实际 options.txt
//!   为 \n / \r\n，不触发。
//! - 非字符串 JSON 值：源 GetString() 抛 InvalidOperationException → 本实现宽容取空串。
//! - SetOption 不可用：契约改为返回 `Result<(), Error>`（`Error::Params`，消息文本逐字保留），
//!   不再 panic!。
//! - 实例级构造：启动器实例目录名（如 `1.20.1-Forge-47.1.0`）与游戏版本（`1.20.1`）不同
//!   → `version_dir` 定位 options.txt，`version` 仍用于版本可用性判断。

use std::collections::HashMap;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use crate::api::options::OptionsProvider as OptionsProviderApi;
use crate::error::Error;
use crate::models::local::{
    GameOption, GameOptionsSnapshot, MinecraftOption, OptionDefinition, OptionViewItem,
};

/// 选项提供方（源：OptionsProvider 具体类，OptionsProvider.cs）。
/// 持有选项定义（options.json）与多语言描述（descriptions.json），
/// 负责 options.txt 的读取/快照/写入与版本可用性过滤。
/// 契约 trait：crate::api::options::OptionsProvider（13 方法）。
pub(crate) struct OptionsProvider {
    /// 游戏根目录（源字段 `_gameDirectory`）
    game_directory: String,
    /// 实例版本目录名（options.txt 路径的 `versions/{version_dir}/` 段；
    /// 启动器实例名如 `1.20.1-Forge-47.1.0`，无 C# 源对应）
    version_dir: String,
    /// 游戏版本（源字段 `_version`，用于版本可用性判断）
    version: String,
    /// 是否使用版本分段目录（源字段 `_versionSpecific`）
    version_specific: bool,
    /// 全部选项定义（源字段 `_options`，options.json）
    options: Vec<MinecraftOption>,
    /// 多语言描述：外层语言键 → 内层选项名键 → 描述文本（源字段 `_descriptions`）
    descriptions: HashMap<String, HashMap<String, String>>,
}

/// 默认描述（源常量 DefaultDescription）
const DEFAULT_DESCRIPTION: &str = "(无描述)";
/// 回退语言（源常量 FallbackLanguage）
const FALLBACK_LANGUAGE: &str = "en-US";

impl OptionsProvider {
    /// 创建选项提供方（源构造函数
    /// `OptionsProvider(string optionsJsonPath, string descriptionsJsonPath,
    /// string minecraftManifest, string gameDirectory, string gameVersion,
    /// bool versionSpecific)`）。⚠️ 签名差异：去掉 `minecraftManifest`——版本可用性
    /// 改为离线版本号比较，不再读清单。
    /// 源对无效 JSON 抛 JsonException / 文件缺失抛 FileNotFoundException →
    /// panic!（消息含原因）；JSON 字面 `null` 源以 `?? new ...` 回退空集合 →
    /// `Option` 反序列化 + unwrap_or_default，等价。
    pub(crate) fn new(
        options_json_path: &str,
        descriptions_json_path: &str,
        game_directory: String,
        game_version: String,
        version_specific: bool,
    ) -> Self {
        // C#: File.ReadAllText + JsonSerializer.Deserialize(...) ?? new List<MinecraftOption>()
        let options_json = fs::read_to_string(options_json_path)
            .unwrap_or_else(|e| panic!("读取 options.json 失败（{options_json_path}）: {e}"));
        let desc_json = fs::read_to_string(descriptions_json_path).unwrap_or_else(|e| {
            panic!("读取 descriptions.json 失败（{descriptions_json_path}）: {e}")
        });
        Self::from_json(
            &options_json,
            &desc_json,
            game_directory,
            game_version.clone(),
            game_version,
            version_specific,
        )
    }

    /// 从 JSON 文本创建选项提供方（无 C# 源对应：启动器把资源 `include_str!` 内嵌，
    /// 不落盘为文件）。`version_dir` 只用于 options.txt 路径，
    /// `game_version` 用于版本可用性判断。
    /// 无效 JSON → panic!（与 `new` 一致，源 JsonException）。
    pub(crate) fn from_json(
        options_json: &str,
        descriptions_json: &str,
        game_directory: String,
        version_dir: String,
        game_version: String,
        version_specific: bool,
    ) -> Self {
        let options: Vec<MinecraftOption> = serde_json::from_str(options_json)
            .unwrap_or_else(|e| panic!("解析 options.json 失败（源 JsonException）: {e}"));

        // C#: ?? new Dictionary<string, Dictionary<string, string>>(StringComparer.OrdinalIgnoreCase)
        // 注：OrdinalIgnoreCase 仅作用于 null 回退分支的空字典 → 行为等价于默认（大小写敏感）
        let descriptions: HashMap<String, HashMap<String, String>> =
            serde_json::from_str(descriptions_json)
                .unwrap_or_else(|e| panic!("解析 descriptions.json 失败（源 JsonException）: {e}"));

        Self {
            game_directory,
            version_dir,
            version: game_version,
            version_specific,
            options,
            descriptions,
        }
    }

    /// 按名称查找选项定义（源：FindOption；`StringComparison.Ordinal` → 精确大小写敏感）
    fn find_option(&self, name: &str) -> Option<&MinecraftOption> {
        self.options.iter().find(|option| option.name == name)
    }

    /// 生成选项定义（源：ToDefinition(MinecraftOption, IReadOnlyDictionary) 重载）：
    /// 使用调用方已加载的配置快照（每次公开调用只读一次文件）+ en-US 语言
    fn to_definition(
        &self,
        option: &MinecraftOption,
        config: &[(String, String)],
    ) -> OptionDefinition {
        self.to_definition_lang(option, config, FALLBACK_LANGUAGE)
    }

    /// 生成选项定义（源：ToDefinition(MinecraftOption, IReadOnlyDictionary, string) 重载；
    /// Rust 无重载 → 逐级改名，同名重命名决策见 api/options.rs）
    fn to_definition_lang(
        &self,
        option: &MinecraftOption,
        config: &[(String, String)],
        language: &str,
    ) -> OptionDefinition {
        // C#: config.TryGetValue(option.Name, out var value) ? value : option.DefaultValue
        let current_value = config
            .iter()
            .find(|(key, _)| key == &option.name)
            .map(|(_, value)| value.clone())
            .unwrap_or_else(|| option.default_value.clone());

        // 当前值是 JSON 数组（resourcePacks/datapacks 等）→ List，覆盖定义推断
        // （这些 key 的 validValues 为空，原推断为 Text）。
        let value_kind = if looks_like_list(&current_value) {
            "List".to_string()
        } else {
            Self::infer_value_kind(&option.valid_values)
        };

        OptionDefinition {
            name: option.name.clone(),
            default_value: option.default_value.clone(),
            current_value,
            description: self.get_description_lang(&option.name, language),
            valid_values_raw: option.valid_values.clone(),
            introduced_version: option.introduced_version.clone(),
            is_available_in_current_version: self.is_option_available_in_version(&option.name),
            value_kind,
        }
    }

    /// 判断选项在当前版本是否可用（源：IsOptionAvailableInVersion，语义按后端
    /// `services/options.rs` 的离线版本号比较）：选项不存在 → false；
    /// introducedVersion 空白 → true；其余见 `is_available_in_version`。
    fn is_option_available_in_version(&self, option_name: &str) -> bool {
        let Some(option) = self.find_option(option_name) else {
            return false;
        };
        is_available_in_version(&option.introduced_version, &self.version)
    }

    /// 推断值类型（语义按后端 `infer_value_kind`）：Boolean → Range → Enum → Text
    fn infer_value_kind(valid_values: &str) -> String {
        if valid_values.eq_ignore_ascii_case("true,false")
            || valid_values.eq_ignore_ascii_case("false,true")
        {
            return "Boolean".to_string();
        }

        if looks_like_range(valid_values) {
            return "Range".to_string();
        }

        if valid_values.contains(',') {
            return "Enum".to_string();
        }

        "Text".to_string()
    }

    /// 选项文件路径（源：GetOptionFilePath）：版本分段 →
    /// `{gameDirectory}/versions/{version_dir}/options.txt`，否则 `{gameDirectory}/options.txt`
    fn get_option_file_path(&self) -> PathBuf {
        if self.version_specific {
            return Path::new(&self.game_directory)
                .join("versions")
                .join(&self.version_dir)
                .join("options.txt");
        }
        Path::new(&self.game_directory).join("options.txt")
    }

    /// 内部有序加载（源：Load 的字典构建部分；Rust 以 Vec 保持插入序以支持
    /// SetOption→Save 写回顺序保真，upsert 语义同 .NET Dictionary）：
    /// - 文件不存在 → 空快照（源 File.Exists 失败分支）；
    /// - 读取失败/非 UTF-8 → `Err(Error::Params)`（不 panic、不降级为空配置）；
    /// - 逐行：空行/纯空白行跳过（IsNullOrWhiteSpace）、`#` 开头注释行跳过；
    /// - 分隔符：取行内**最早出现**的 `:` 或 `=`（值里可能含 `=`，先判 `=` 会截断
    ///   `resourcePacks:["a=b.zip"]`）；键取分隔符前、值取分隔符后，两侧 Trim；
    ///   无分隔符的行跳过；重复键原位替换、新键追加（源 `dict[key] = value`）。
    fn load_internal(&self) -> Result<Vec<(String, String)>, Error> {
        let lock = options_lock(&self.get_option_file_path());
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        self.load_unlocked()
    }

    fn update_options(&self, update: impl FnOnce(&mut Vec<(String, String)>)) -> Result<(), Error> {
        let lock = options_lock(&self.get_option_file_path());
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut config = self.load_unlocked()?;
        update(&mut config);
        let option_file_path = self.get_option_file_path();
        self.save_internal(&config).map_err(|e| Error::Params {
            message: format!("写入 options.txt 失败（{option_file_path:?}）: {e}"),
            source: None,
        })
    }

    fn load_unlocked(&self) -> Result<Vec<(String, String)>, Error> {
        let mut dict: Vec<(String, String)> = Vec::new();
        let option_file_path = self.get_option_file_path();
        let content = match fs::read_to_string(&option_file_path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(dict),
            Err(e) => {
                return Err(Error::Params {
                    message: format!("读取 options.txt 失败（{option_file_path:?}）: {e}"),
                    source: Some(Box::new(e)),
                });
            }
        };
        // 源 ReadAllLines（UTF-8 默认编码）自动剥离 BOM
        let content = content.strip_prefix('\u{FEFF}').unwrap_or(&content);

        for line in content.lines() {
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(index) = line.find([':', '=']) {
                let (key, value) = line.split_at(index);
                // 分隔符是 ASCII，value 从第 1 字节起必为字符边界
                upsert(
                    &mut dict,
                    key.trim().to_string(),
                    value[1..].trim().to_string(),
                );
            }
        }
        Ok(dict)
    }

    /// 写回 options.txt（源：Save(Dictionary)）：
    /// 每行 `{key}:{value}`（冒号分隔 + `\n`，源 WriteLine），UTF-8 无 BOM（源 StreamWriter
    /// 默认编码）；StreamWriter 截断语义 == File::create；IO 失败由调用方映射为 `Error`。
    /// 先建父目录（后端同行为）：首次写入时实例版本目录可能尚不存在。
    fn save_internal(&self, config: &[(String, String)]) -> std::io::Result<()> {
        let option_file_path = self.get_option_file_path();
        if let Some(parent) = option_file_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut writer = BufWriter::new(fs::File::create(&option_file_path)?);
        for (key, value) in config {
            writeln!(writer, "{key}:{value}")?;
        }
        writer.flush()
    }
}

pub(crate) fn options_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    // 文件和版本目录都可能尚未创建。解析已存在的祖先，保持首次写入前后的键一致。
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let key = path
        .ancestors()
        .skip(1)
        .find_map(|parent| {
            let dir = parent.canonicalize().ok()?;
            Some(
                dir.join(path.strip_prefix(parent).ok()?)
                    .with_file_name("options.txt"),
            )
        })
        .unwrap_or(path);
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

/// 字典语义 upsert（同 .NET `dict[key] = value`）：
/// 已存在 key → 原位替换值（.NET Dictionary 保留插入位）；否则追加末尾
fn upsert(dict: &mut Vec<(String, String)>, key: String, value: String) {
    if let Some(entry) = dict.iter_mut().find(|(k, _)| *k == key) {
        entry.1 = value;
    } else {
        dict.push((key, value));
    }
}

/// 离线版本号比较（语义同后端 `services/options.rs`）：introduced 为空 → 可用；
/// 任一侧解析失败 → 可用；否则补齐到同长度（尾部补 0）后逐段比较，
/// 当前版本 >= 引入版本 → 可用（`1.13 == 1.13.0`）。
fn is_available_in_version(introduced: &str, game_version: &str) -> bool {
    if introduced.trim().is_empty() {
        return true;
    }
    let Some(mut introduced) = parse_version(introduced) else {
        return true;
    };
    let Some(mut current) = parse_version(game_version) else {
        return true;
    };
    let len = introduced.len().max(current.len());
    introduced.resize(len, 0);
    current.resize(len, 0);
    current >= introduced
}

/// 解析 `1.20.1` → [1, 20, 1]；非数字段（如快照名）→ None
fn parse_version(v: &str) -> Option<Vec<u32>> {
    let mut parts = Vec::new();
    for seg in v.trim().split('.') {
        parts.push(seg.trim().parse::<u32>().ok()?);
    }
    Some(parts)
}

/// 当前值是否为 JSON 数组形态（如 options.txt 的 `resourcePacks:["vanilla","foo.zip"]`）
/// → 前端按列表（可增删 chips）展示。
fn looks_like_list(value: &str) -> bool {
    let trimmed = value.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return false;
    }
    matches!(
        serde_json::from_str::<serde_json::Value>(trimmed),
        Ok(serde_json::Value::Array(_))
    )
}

/// 区间形态（语义同后端 `looks_like_range`：`数字 [-–] 数字`）
fn looks_like_range(value: &str) -> bool {
    for sep in ['–', '-'] {
        if let Some((a, b)) = value.trim().split_once(sep)
            && a.trim().parse::<f64>().is_ok()
            && b.trim().parse::<f64>().is_ok()
        {
            return true;
        }
    }
    false
}

impl OptionsProviderApi for OptionsProvider {
    /// 加载选项快照（源：Load）：options.txt 不存在 → 空快照；
    /// 读取失败 → `Err(Error::Params)`；行格式见 load_internal
    /// （`#` 注释/空行跳过、`=`/`:` 分隔、Trim）。
    /// 契约返回 GameOptionsSnapshot（HashMap 视图；内部有序 Vec 仅供写回顺序保真）
    fn load(&self) -> Result<GameOptionsSnapshot, Error> {
        Ok(GameOptionsSnapshot::new(
            self.load_internal()?.into_iter().collect(),
        ))
    }

    /// 设置选项值（源：SetOption(string name, string value)）：
    /// 选项不存在或当前版本不可用 → `Error::Params`（源 InvalidOperationException，
    /// 消息文本逐字保留）；读取/写盘失败 → `Error::Params`。
    /// 写入顺序：加载现有配置（有序）→ upsert 新值 → 整体写回
    fn set_option(&self, name: &str, value: &str) -> Result<(), Error> {
        if !self.is_option_available_in_version(name) {
            return Err(Error::Params {
                message: format!(
                    "Option '{name}' is not available in version '{}'.",
                    self.version
                ),
                source: None,
            });
        }

        self.update_options(|config| upsert(config, name.to_string(), value.to_string()))
    }

    /// 设置选项值（源：SetOption(GameOption option) 重载，改名 set_option_from）
    fn set_option_from(&self, option: &GameOption) -> Result<(), Error> {
        self.set_option(&option.option_name, &option.option_value)
    }

    /// 获取指定选项的当前值（源：GetCurrentValue）：不存在 → 空串（源 string.Empty）；
    /// 读取失败 → `Err(Error::Params)`
    fn get_current_value(&self, name: &str) -> Result<String, Error> {
        Ok(self
            .load_internal()?
            .into_iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
            .unwrap_or_default())
    }

    /// 获取指定选项的值（源：GetOption；与 GetCurrentValue 均返回 string，语义依源实现）
    fn get_option(&self, option_name: &str) -> Result<String, Error> {
        self.get_current_value(option_name)
    }

    /// 获取全部选项定义（源：GetDefinitions；单次加载配置 + en-US 语言）
    fn get_definitions(&self) -> Result<Vec<OptionDefinition>, Error> {
        let config = self.load_internal()?;
        Ok(self
            .options
            .iter()
            .map(|option| self.to_definition(option, &config))
            .collect())
    }

    /// 按名称获取选项定义（源：GetDefinition，`OptionDefinition?` → Option）；
    /// 单次加载配置，只构造目标定义
    fn get_definition(&self, name: &str) -> Result<Option<OptionDefinition>, Error> {
        let Some(option) = self.find_option(name) else {
            return Ok(None);
        };
        let config = self.load_internal()?;
        Ok(Some(self.to_definition(option, &config)))
    }

    /// 获取指定语言的选项展示条目（源：GetOptionViewItems(string language)）：
    /// 单次加载配置，逐选项生成 OptionDefinition 后按字段拷贝为 OptionViewItem
    fn get_option_view_items(&self, language: &str) -> Result<Vec<OptionViewItem>, Error> {
        let config = self.load_internal()?;
        Ok(self
            .options
            .iter()
            .map(|option| {
                let definition = self.to_definition_lang(option, &config, language);
                OptionViewItem {
                    name: definition.name,
                    default_value: definition.default_value,
                    current_value: definition.current_value,
                    description: definition.description,
                    valid_values_raw: definition.valid_values_raw,
                    introduced_version: definition.introduced_version,
                    is_available_in_current_version: definition.is_available_in_current_version,
                    value_kind: definition.value_kind,
                }
            })
            .collect())
    }

    /// 获取 Minecraft 原生选项列表（源：GetOptions）：仅返回当前版本可用的选项定义
    fn get_options(&self) -> Vec<MinecraftOption> {
        self.options
            .iter()
            .filter(|option| self.is_option_available_in_version(&option.name))
            .cloned()
            .collect()
    }

    /// 获取当前选项列表（源：GetCurrentOptions）
    fn get_current_options(&self) -> Result<Vec<GameOption>, Error> {
        Ok(self
            .load_internal()?
            .into_iter()
            .map(|(option_name, option_value)| GameOption {
                option_name,
                option_value,
            })
            .collect())
    }

    /// 获取全部选项列表（源：GetAllOptions）
    fn get_all_options(&self) -> Result<Vec<GameOption>, Error> {
        Ok(self
            .load_internal()?
            .into_iter()
            .map(|(option_name, option_value)| GameOption {
                option_name,
                option_value,
            })
            .collect())
    }

    /// 获取选项描述（源：GetDescription(string name)）：en-US 回退语言
    fn get_description(&self, name: &str) -> String {
        self.get_description_lang(name, FALLBACK_LANGUAGE)
    }

    /// 获取指定语言的选项描述（源：GetDescription(string name, string language) 重载，
    /// 改名 get_description_lang）：
    /// 回退链：`language` 命中且非空白 → 返回；否则 `en-US` 命中且非空白 → 返回；
    /// 否则默认 "(无描述)"（每级 `IsNullOrWhiteSpace` → `trim().is_empty()`）
    fn get_description_lang(&self, name: &str, language: &str) -> String {
        if let Some(language_descriptions) = self.descriptions.get(language) {
            if let Some(description) = language_descriptions.get(name) {
                if !description.trim().is_empty() {
                    return description.clone();
                }
            }
        }

        if let Some(fallback_descriptions) = self.descriptions.get(FALLBACK_LANGUAGE) {
            if let Some(fallback_description) = fallback_descriptions.get(name) {
                if !fallback_description.trim().is_empty() {
                    return fallback_description.clone();
                }
            }
        }

        DEFAULT_DESCRIPTION.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPTIONS_JSON: &str = r#"[
        {"name":"resourcePacks","defaultValue":"[]","validValues":"","introducedVersion":"","introducedVersionRaw":"","category":""},
        {"name":"fov","defaultValue":"70","validValues":"30-110","introducedVersion":"1.13","introducedVersionRaw":"1.13","category":""},
        {"name":"fov_new","defaultValue":"70","validValues":"30-110","introducedVersion":"1.13.0","introducedVersionRaw":"1.13.0","category":""},
        {"name":"toggle","defaultValue":"off","validValues":"true,false","introducedVersion":"","introducedVersionRaw":"","category":""}
    ]"#;
    const DESCRIPTIONS_JSON: &str = r#"{"en-US":{"fov":"Field of View"}}"#;

    fn temp_root(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qomicex-options-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn provider(root: &Path, version_dir: &str, game_version: &str) -> OptionsProvider {
        OptionsProvider::from_json(
            OPTIONS_JSON,
            DESCRIPTIONS_JSON,
            root.to_string_lossy().into_owned(),
            version_dir.to_string(),
            game_version.to_string(),
            true,
        )
    }

    #[test]
    fn update_excludes_only_the_same_file_after_loading() {
        let root = temp_root("lock-scope");
        let options = provider(&root, "shared", "1.20.1");
        let path = options.get_option_file_path();
        options
            .update_options(|_| {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        let same = options_lock(&path);
                        assert!(matches!(
                            same.try_lock(),
                            Err(std::sync::TryLockError::WouldBlock)
                        ));
                        let other = options_lock(&root.join("options.txt"));
                        assert!(other.try_lock().is_ok());
                    });
                });
            })
            .unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_providers_keep_both_updates() {
        let root = temp_root("concurrent");
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for (key, value) in [("toggle", "on"), ("fov", "0.75")] {
                let options = provider(&root, "shared", "1.20.1");
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    options.set_option(key, value).unwrap();
                });
            }
        });
        let written = fs::read_to_string(root.join("versions/shared/options.txt")).unwrap();
        assert!(written.lines().any(|line| line == "toggle:on"));
        assert!(written.lines().any(|line| line == "fov:0.75"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn instance_dir_and_game_version_are_separate() {
        let root = temp_root("split");
        let version_dir = "1.20.1-Forge-47.1.0";
        let instance_root = root.join("versions").join(version_dir);
        fs::create_dir_all(&instance_root).unwrap();
        fs::write(
            instance_root.join("options.txt"),
            "resourcePacks:[\"a\",\"b\"]\n",
        )
        .unwrap();

        let options = provider(&root, version_dir, "1.20.1");
        options.set_option("toggle", "on").unwrap();

        let written = fs::read_to_string(instance_root.join("options.txt")).unwrap();
        assert!(written.contains("toggle:on"), "{written}");
        assert!(!root.join("options.txt").exists());
        assert!(!root.join("versions").join("1.20.1").exists());

        assert_eq!(
            options
                .get_definition("resourcePacks")
                .unwrap()
                .unwrap()
                .value_kind,
            "List"
        );
        assert!(
            options
                .get_definition("fov")
                .unwrap()
                .unwrap()
                .is_available_in_current_version
        );
        assert!(
            !provider(&root, version_dir, "1.8")
                .get_definition("fov")
                .unwrap()
                .unwrap()
                .is_available_in_current_version
        );
        assert_eq!(options.get_description("fov"), "Field of View");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn set_option_rejects_unknown_option_and_reports_write_failure() {
        let root = temp_root("errors");
        let options = provider(&root, "missing-dir", "1.20.1");

        let message = options.set_option("nope", "x").unwrap_err().to_string();
        assert!(
            message.contains("Option 'nope' is not available in version '1.20.1'"),
            "{message}"
        );

        // 只读文件 → 读取成功但 File::create 失败
        let instance_root = root.join("versions").join("missing-dir");
        fs::create_dir_all(&instance_root).unwrap();
        let option_path = instance_root.join("options.txt");
        fs::write(&option_path, "toggle:off\n").unwrap();
        let mut permissions = fs::metadata(&option_path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&option_path, permissions).unwrap();

        let message = options.set_option("toggle", "on").unwrap_err().to_string();
        assert!(message.contains("写入 options.txt 失败"), "{message}");

        let mut permissions = fs::metadata(&option_path).unwrap().permissions();
        permissions.set_readonly(false);
        fs::set_permissions(&option_path, permissions).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_takes_earliest_separator_and_round_trips_value_with_equals() {
        let root = temp_root("separator");
        let version_dir = "1.20.1-Forge-47.1.0";
        let instance_root = root.join("versions").join(version_dir);
        fs::create_dir_all(&instance_root).unwrap();
        fs::write(
            instance_root.join("options.txt"),
            "resourcePacks:[\"a=b.zip\"]\nfov=0.5\n",
        )
        .unwrap();

        let options = provider(&root, version_dir, "1.20.1");
        assert_eq!(
            options.get_current_value("resourcePacks").unwrap(),
            "[\"a=b.zip\"]"
        );
        assert_eq!(options.get_current_value("fov").unwrap(), "0.5");

        options.set_option("fov", "0.75").unwrap();

        let written = fs::read_to_string(instance_root.join("options.txt")).unwrap();
        assert!(written.contains("resourcePacks:[\"a=b.zip\"]"), "{written}");
        assert!(written.contains("fov:0.75"), "{written}");
        assert_eq!(
            options.get_current_value("resourcePacks").unwrap(),
            "[\"a=b.zip\"]"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_skips_blank_comment_and_separatorless_lines() {
        let root = temp_root("skip");
        let version_dir = "1.20.1-Forge-47.1.0";
        let instance_root = root.join("versions").join(version_dir);
        fs::create_dir_all(&instance_root).unwrap();
        fs::write(
            instance_root.join("options.txt"),
            "#comment\n\n   \nno-separator\ntoggle:on\n",
        )
        .unwrap();

        let options = provider(&root, version_dir, "1.20.1");
        let current = options.get_current_options().unwrap();
        assert_eq!(current.len(), 1, "{current:?}");
        assert_eq!(current[0].option_name, "toggle");
        assert_eq!(current[0].option_value, "on");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn set_option_creates_missing_parent_directory() {
        let root = temp_root("mkdir");
        let version_dir = "1.20.1-Forge-47.1.0";
        let options = provider(&root, version_dir, "1.20.1");

        options.set_option("toggle", "on").unwrap();

        let written =
            fs::read_to_string(root.join("versions").join(version_dir).join("options.txt"))
                .unwrap();
        assert_eq!(written, "toggle:on\n");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unreadable_options_txt_returns_error_instead_of_panicking() {
        let root = temp_root("unreadable");
        let version_dir = "1.20.1-Forge-47.1.0";
        let instance_root = root.join("versions").join(version_dir);
        fs::create_dir_all(&instance_root).unwrap();
        // 非 UTF-8 字节 → read_to_string 失败
        fs::write(instance_root.join("options.txt"), [0xFF, 0xFE, 0x00]).unwrap();

        let options = provider(&root, version_dir, "1.20.1");
        let message = options.get_current_value("fov").unwrap_err().to_string();
        assert!(message.contains("读取 options.txt 失败"), "{message}");
        assert!(
            options.get_option_view_items("en-US").is_err(),
            "读取失败必须返回 Err"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn version_comparison_pads_missing_segments_with_zero() {
        assert!(is_available_in_version("1.13.0", "1.13"));
        assert!(is_available_in_version("1.13", "1.13.0"));
        assert!(!is_available_in_version("1.13.0", "1.12.2"));

        let root = temp_root("version-pad");
        let options = provider(&root, "1.13-Forge-1", "1.13");
        assert!(
            options
                .get_definition("fov_new")
                .unwrap()
                .unwrap()
                .is_available_in_current_version
        );
        assert!(
            !provider(&root, "1.12.2-Forge-1", "1.12.2")
                .get_definition("fov_new")
                .unwrap()
                .unwrap()
                .is_available_in_current_version
        );

        let _ = fs::remove_dir_all(&root);
    }
}
