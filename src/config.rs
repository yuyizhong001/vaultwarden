use std::{
    env::consts::EXE_SUFFIX,
    fmt,
    process::exit,
    sync::{
        LazyLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use job_scheduler_ng::Schedule;
use reqwest::Url;
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};

use crate::{
    error::Error,
    storage,
    util::{
        FeatureFlagFilter, get_active_web_release, get_env, get_env_bool, is_valid_email,
        parse_experimental_client_feature_flags,
    },
};

static CONFIG_FILE: LazyLock<String> = LazyLock::new(|| {
    let data_folder = get_env("DATA_FOLDER").unwrap_or_else(|| String::from("data"));
    get_env("CONFIG_FILE").unwrap_or_else(|| storage::join_path(&data_folder, "config.json"))
});

static CONFIG_FILE_PARENT_DIR: LazyLock<String> =
    LazyLock::new(|| storage::parent(&CONFIG_FILE).unwrap_or_else(|| "data".to_owned()));

static CONFIG_FILENAME: LazyLock<String> =
    LazyLock::new(|| storage::file_name(&CONFIG_FILE).unwrap_or_else(|| "config.json".to_owned()));

pub static SKIP_CONFIG_VALIDATION: AtomicBool = AtomicBool::new(false);

pub static CONFIG: LazyLock<Config> = LazyLock::new(|| {
    std::thread::spawn(|| {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap_or_else(|e| {
            println!("Error loading config:\n  {e:?}\n");
            exit(12)
        });

        rt.block_on(Config::load()).unwrap_or_else(|e| {
            println!("Error loading config:\n  {e:?}\n");
            exit(12)
        })
    })
    .join()
    .unwrap_or_else(|e| {
        println!("Error loading config:\n  {e:?}\n");
        exit(12)
    })
});

pub type Pass = String;

macro_rules! make_config {
    // Support string print
    ( @supportstr $name:ident, $value:expr, Pass, option ) => { serde_json::to_value(&$value.as_ref().map(|_| String::from("***"))).unwrap() }; // Optional pass, we map to an Option<String> with "***"
    ( @supportstr $name:ident, $value:expr, Pass, $none_action:ident ) => { "***".into() }; // Required pass, we return "***"
    ( @supportstr $name:ident, $value:expr, $ty:ty, option ) => { serde_json::to_value(&$value).unwrap() }; // Optional other or string, we convert to json
    ( @supportstr $name:ident, $value:expr, String, $none_action:ident ) => { $value.as_str().into() }; // Required string value, we convert to json
    ( @supportstr $name:ident, $value:expr, $ty:ty, $none_action:ident ) => { ($value).into() }; // Required other value, we return as is or convert to json

    // Group or empty string
    ( @show ) => { "" };
    ( @show $lit:literal ) => { $lit };

    // Wrap the optionals in an Option type
    ( @type $ty:ty, option) => { Option<$ty> };
    ( @type $ty:ty, $id:ident) => { $ty };

    // Generate the values depending on none_action
    ( @build $value:expr, $config:expr, option, ) => { $value };
    ( @build $value:expr, $config:expr, def, $default:expr ) => { $value.unwrap_or($default) };
    ( @build $value:expr, $config:expr, auto, $default_fn:expr ) => {{
        match $value {
            Some(v) => v,
            None => {
                let f: &dyn Fn(&ConfigItems) -> _ = &$default_fn;
                f($config)
            }
        }
    }};
    ( @build $value:expr, $config:expr, generated, $default_fn:expr ) => {{
        let f: &dyn Fn(&ConfigItems) -> _ = &$default_fn;
        f($config)
    }};

    ( @getenv $name:expr, bool ) => { get_env_bool($name) };
    ( @getenv $name:expr, $ty:ident ) => { get_env($name) };

    ($(
        $(#[doc = $groupdoc:literal])?
        $group:ident $(: $group_enabled:ident)? {
        $(
            $(#[doc = $doc:literal])+
            $name:ident : $ty:ident, $editable:literal, $none_action:ident $(, $default:expr)?;
        )+},
    )+) => {
        pub struct Config { inner: RwLock<Inner> }

        struct Inner {
            rocket_shutdown_handle: Option<rocket::Shutdown>,

            templates: Handlebars<'static>,
            config: ConfigItems,

            _env: ConfigBuilder,
            _usr: ConfigBuilder,

            _overrides: Vec<&'static str>,
        }

        // Custom Deserialize for ConfigBuilder, mainly based upon https://serde.rs/deserialize-struct.html
        // This deserialize doesn't care if there are keys missing, or if there are duplicate keys
        // In case of duplicate keys (which should never be possible unless manually edited), the last value is used!
        // Main reason for this is removing the `visit_seq` function, which causes a lot of code generation not needed or used for this struct.
        impl<'de> Deserialize<'de> for ConfigBuilder {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                const FIELDS: &[&str] = &[
                $($(
                    stringify!($name),
                )+)+
                ];

                #[allow(non_camel_case_types)]
                enum Field {
                $($(
                    $name,
                )+)+
                    __ignore,
                }

                impl<'de> Deserialize<'de> for Field {
                    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
                    where
                        D: Deserializer<'de>,
                    {
                        struct FieldVisitor;

                        impl Visitor<'_> for FieldVisitor {
                            type Value = Field;

                            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                                formatter.write_str("ConfigBuilder field identifier")
                            }

                            #[inline]
                            fn visit_str<E>(self, value: &str) -> Result<Field, E>
                            where
                                E: de::Error,
                            {
                                match value {
                                $($(
                                    stringify!($name) => Ok(Field::$name),
                                )+)+
                                    _ => Ok(Field::__ignore),
                                }
                            }
                        }

                        deserializer.deserialize_identifier(FieldVisitor)
                    }
                }

                struct ConfigBuilderVisitor;

                impl<'de> Visitor<'de> for ConfigBuilderVisitor {
                    type Value = ConfigBuilder;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("struct ConfigBuilder")
                    }

                    #[inline]
                    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
                    where
                        A: MapAccess<'de>,
                    {
                        let mut builder = ConfigBuilder::default();
                        while let Some(key) = map.next_key()? {
                            match key {
                            $($(
                                Field::$name => {
                                    if builder.$name.is_some() {
                                        return Err(de::Error::duplicate_field(stringify!($name)));
                                    }
                                    builder.$name = map.next_value()?;
                                }
                            )+)+
                                Field::__ignore => {
                                    let _ = map.next_value::<de::IgnoredAny>()?;
                                }
                            }
                        }
                        Ok(builder)
                    }
                }

                deserializer.deserialize_struct("ConfigBuilder", FIELDS, ConfigBuilderVisitor)
            }
        }

        #[derive(Clone, Default, Serialize)]
        pub struct ConfigBuilder {
            $($(
                #[serde(skip_serializing_if = "Option::is_none")]
                $name: Option<$ty>,
            )+)+
        }

        impl ConfigBuilder {
            fn from_env() -> Self {
                let env_file = get_env("ENV_FILE").unwrap_or_else(|| String::from(".env"));
                match dotenvy::from_path(&env_file) {
                    Ok(_) => {
                        println!("[INFO] Using environment file `{env_file}` for configuration.\n");
                    },
                    Err(e) => match e {
                        dotenvy::Error::LineParse(msg, pos) => {
                            println!("[ERROR] Failed parsing environment file: `{env_file}`\nNear {msg:?} on position {pos}\nPlease fix and restart!\n");
                            exit(255);
                        },
                        dotenvy::Error::Io(ioerr) => match ioerr.kind() {
                            std::io::ErrorKind::NotFound => {
                                // Only exit if this environment variable is set, but the file was not found.
                                // This prevents incorrectly configured environments.
                                if let Some(env_file) = get_env::<String>("ENV_FILE") {
                                    println!("[ERROR] The configured ENV_FILE `{env_file}` was not found!\n");
                                    exit(255);
                                }
                            },
                            std::io::ErrorKind::PermissionDenied => {
                                println!("[ERROR] Permission denied while trying to read environment file `{env_file}`!\n");
                                exit(255);
                            },
                            _ => {
                                println!("[ERROR] Reading environment file `{env_file}` failed:\n{ioerr:?}\n");
                                exit(255);
                            }
                        },
                        _ => {
                            println!("[ERROR] Reading environment file `{env_file}` failed:\n{e:?}\n");
                            exit(255);
                        }
                    }
                };

                let mut builder = ConfigBuilder::default();
                $($(
                    builder.$name = make_config! { @getenv pastey::paste!(stringify!([<$name:upper>])), $ty };
                )+)+

                builder
            }

            async fn from_file() -> Result<Self, Error> {
                let operator = storage::operator_for_path(&CONFIG_FILE_PARENT_DIR)?;
                let config_bytes = operator.read(&CONFIG_FILENAME).await?;
                println!("[INFO] Using saved config from `{}` for configuration.\n", *CONFIG_FILE);
                serde_json::from_slice(&config_bytes.to_vec()).map_err(Into::into)
            }

            fn clear_non_editable(&mut self) {
                $($(
                    if !$editable {
                        self.$name = None;
                    }
                )+)+
            }

            /// Merges the values of both builders into a new builder.
            /// If both have the same element, `other` wins.
            fn merge(&self, other: &Self, show_overrides: bool, overrides: &mut Vec<&str>) -> Self {
                let mut builder = self.clone();
                $($(
                    if let v @Some(_) = &other.$name {
                        builder.$name = v.clone();

                        if self.$name.is_some() {
                            overrides.push(pastey::paste!(stringify!([<$name:upper>])));
                        }
                    }
                )+)+

                if show_overrides && !overrides.is_empty() {
                    // We can't use warn! here because logging isn't setup yet.
                    println!("[WARNING] The following environment variables are being overridden by the config.json file.");
                    println!("[WARNING] Please use the admin panel to make changes to them:");
                    println!("[WARNING] {}\n", overrides.join(", "));
                }

                builder
            }

            fn build(&self) -> ConfigItems {
                let mut config = ConfigItems::default();
                let _domain_set = self.domain.is_some();
                $($(
                    config.$name = make_config! { @build self.$name.clone(), &config, $none_action, $($default)? };
                )+)+
                config.domain_set = _domain_set;

                config.domain = config.domain.trim_end_matches('/').to_string();

                config.signups_domains_whitelist = config.signups_domains_whitelist.trim().to_lowercase();
                config.org_creation_users = config.org_creation_users.trim().to_lowercase();


                // Copy the values from the deprecated flags to the new ones
                if config.http_request_block_regex.is_none() {
                    config.http_request_block_regex = config.icon_blacklist_regex.clone();
                }

                config
            }
        }

        #[derive(Clone, Default)]
        struct ConfigItems { $($( $name: make_config! {@type $ty, $none_action}, )+)+ }

        #[derive(Serialize)]
        struct ElementDoc {
            name: &'static str,
            description: &'static str,
        }

        #[derive(Serialize)]
        struct ElementData {
            editable: bool,
            name: &'static str,
            value: serde_json::Value,
            default: serde_json::Value,
            #[serde(rename = "type")]
            r#type: &'static str,
            doc: ElementDoc,
            overridden: bool,
        }

        #[derive(Serialize)]
        pub struct GroupData {
            group: &'static str,
            grouptoggle: &'static str,
            groupdoc: &'static str,
            elements: Vec<ElementData>,
        }

        #[allow(unused)]
        impl Config {
            $($(
                $(#[doc = $doc])+
                pub fn $name(&self) -> make_config! {@type $ty, $none_action} {
                    self.inner.read().unwrap().config.$name.clone()
                }
            )+)+

            pub fn prepare_json(&self) -> serde_json::Value {
                fn get_form_type(rust_type: &'static str) -> &'static str {
                    match rust_type {
                        "Pass" => "password",
                        "String" => "text",
                        "bool" => "checkbox",
                        _ => "number"
                    }
                }

                fn get_doc(doc_str: &'static str) -> ElementDoc {
                    let mut split = doc_str.split("|>").map(str::trim);
                    ElementDoc {
                        name: split.next().unwrap_or_default(),
                        description: split.next().unwrap_or_default(),
                    }
                }

                let (def, cfg, overridden) = {
                    // Lock the inner as short as possible and clone what is needed to prevent deadlocks
                    let inner = &self.inner.read().unwrap();
                    (inner._env.build(), inner.config.clone(), inner._overrides.clone())
                };

                let data: Vec<GroupData> = vec![
                $( // This repetition is for each group
                    GroupData {
                        group: stringify!($group),
                        grouptoggle: stringify!($($group_enabled)?),
                        groupdoc: (make_config! { @show $($groupdoc)? }),

                        elements: vec![
                        $( // This repetition is for each element within a group
                            ElementData {
                                editable: $editable,
                                name: stringify!($name),
                                value: serde_json::to_value(&cfg.$name).unwrap_or_default(),
                                default: serde_json::to_value(&def.$name).unwrap_or_default(),
                                r#type: get_form_type(stringify!($ty)),
                                doc: get_doc(concat!($($doc),+)),
                                overridden: overridden.contains(&pastey::paste!(stringify!([<$name:upper>]))),
                            },
                        )+], // End of elements repetition
                    },
                )+]; // End of groups repetition
                serde_json::to_value(data).unwrap()
            }

            pub fn get_support_json(&self) -> serde_json::Value {
                /// We map over the string and remove all alphanumeric, _ and - characters.
                /// This is the fastest way (within micro-seconds) instead of using a regex (which takes mili-seconds)
                fn privacy_mask(value: &str) -> String {
                    let mut n: u16 = 0;
                    let mut colon_match = false;
                    value
                        .chars()
                        .map(|c| {
                            n += 1;
                            match c {
                                ':' if n <= 11 => {
                                    colon_match = true;
                                    c
                                }
                                '/' if n <= 13 && colon_match => c,
                                ',' => c,
                                _ => '*',
                            }
                        })
                        .collect::<String>()
                }

                // Define which config keys need to be masked.
                // Pass types will always be masked and no need to put them in the list.
                // Besides Pass, only String types will be masked via privacy_mask.
                const PRIVACY_CONFIG: &[&str] = &[
                    "allowed_connect_src",
                    "allowed_iframe_ancestors",
                    "database_url",
                    "domain_origin",
                    "domain_path",
                    "domain",
                    "helo_name",
                    "org_creation_users",
                    "signups_domains_whitelist",
                    "_smtp_img_src",
                    "smtp_from_name",
                    "smtp_from",
                    "smtp_host",
                    "smtp_username",
                    "sso_authority",
                    "sso_callback_path",
                    "sso_client_id",
                ];

                let cfg = {
                    // Lock the inner as short as possible and clone what is needed to prevent deadlocks
                    let inner = &self.inner.read().unwrap();
                    inner.config.clone()
                };

                serde_json::Value::Object({
                    let mut json = serde_json::Map::new();
                    $($(
                        json.insert(String::from(stringify!($name)), make_config! { @supportstr $name, cfg.$name, $ty, $none_action });
                    )+)+;
                    // Loop through all privacy sensitive keys and mask them
                    for mask_key in PRIVACY_CONFIG {
                        if let Some(value) = json.get_mut(*mask_key) {
                            if let Some(s) = value.as_str() {
                                *value = privacy_mask(s).into();
                            }
                        }
                    }
                    json
                })
            }

            pub fn get_overrides(&self) -> Vec<&'static str> {
                let overrides = {
                    let inner = &self.inner.read().unwrap();
                    inner._overrides.clone()
                };
                overrides
            }
        }
    };
}

//STRUCTURE:
// /// Short description (without this they won't appear on the list)
// group {
//   /// Friendly Name |> Description (Optional)
//   name: type, is_editable, action, <default_value (Optional)>
// }
//
// Where action applied when the value wasn't provided and can be:
//  def:       Use a default value
//  auto:      Value is auto generated based on other values
//  option:    Value is optional
//  generated: Value is always autogenerated and it's original value ignored
make_config! {
    folders {
        ///  数据文件夹 |> 主数据文件夹
        data_folder:            String, false,  def,    "data".to_owned();
        /// 数据库 URL
        database_url:           String, false,  auto,   |c| format!("sqlite://{}", storage::join_path(&c.data_folder, "db.sqlite3"));
        /// 图标缓存文件夹
        icon_cache_folder:      String, false,  auto,   |c| storage::join_path(&c.data_folder, "icon_cache");
        /// 附件文件夹
        attachments_folder:     String, false,  auto,   |c| storage::join_path(&c.data_folder, "attachments");
        /// 发送文件夹
        sends_folder:           String, false,  auto,   |c| storage::join_path(&c.data_folder, "sends");
        /// 临时文件夹 |> 用于存储临时文件上传
        tmp_folder:             String, false,  auto,   |c| storage::join_path(&c.data_folder, "tmp");
        /// 模板文件夹
        templates_folder:       String, false,  auto,   |c| storage::join_path(&c.data_folder, "templates");
        /// 会话 JWT 密钥
        rsa_key_filename:       String, false,  auto,   |c| storage::join_path(&c.data_folder, "rsa_key");
        /// Web 密码库文件夹
        web_vault_folder:       String, false,  def,    "web-vault/".to_owned();
    },
    ws {
        /// 启用 WebSocket 通知
        enable_websocket:       bool,   false,  def,    true;
    },
    push {
        /// 启用推送通知
        push_enabled:           bool,   false,  def,    false;
        /// 推送中继地址
        push_relay_uri:         String, false,  def,    "https://push.bitwarden.com".to_owned();
        /// 推送身份认证地址
        push_identity_uri:      String, false,  def,    "https://identity.bitwarden.com".to_owned();
        /// 安装 ID |> 从 https://bitwarden.com/host 获取的安装 ID
        push_installation_id:   Pass,   false,  def,    String::new();
        /// 安装密钥 |> 从 https://bitwarden.com/host 获取的安装密钥
        push_installation_key:  Pass,   false,  def,    String::new();
    },
    jobs {
        /// 任务调度轮询间隔 |> 任务调度线程检查任务的频率。
        /// 设置为 0 以全局禁用定时任务。
        job_poll_interval_ms:   u64,    false,  def,    30_000;
        /// 发送清理计划 |> 检查已过期 Send 的定时任务 Cron 表达式。
        /// 默认每小时。留空以禁用此任务。
        send_purge_schedule:    String, false,  def,    "0 5 * * * *".to_owned();
        /// 回收站清理计划 |> 检查永久删除回收站项目的定时任务 Cron 表达式。
        /// 默认每天。留空以禁用此任务。
        trash_purge_schedule:   String, false,  def,    "0 5 0 * * *".to_owned();
        /// 未完成双重验证登录清理计划 |> 检查未完成双重验证登录的定时任务 Cron 表达式。
        /// 默认每分钟一次。留空以禁用此任务。
        incomplete_2fa_schedule: String, false,  def,   "30 * * * * *".to_owned();
        /// 紧急通知提醒计划 |> 向紧急访问授权人发送过期提醒的定时任务 Cron 表达式。
        /// 默认每小时（整点后 3 分钟）。留空以禁用此任务。
        emergency_notification_reminder_schedule:   String, false,  def,    "0 3 * * * *".to_owned();
        /// 紧急请求超时计划 |> 批准已达到所需等待时间的紧急访问请求的定时任务 Cron 表达式。
        /// 默认每小时（整点后 7 分钟）。留空以禁用此任务。
        emergency_request_timeout_schedule:   String, false,  def,    "0 7 * * * *".to_owned();
        /// 事件清理计划 |> 清理事件表中旧事件的定时任务 Cron 表达式。
        /// 默认每天。留空以禁用此任务。
        event_cleanup_schedule:   String, false,  def,    "0 10 0 * * *".to_owned();
        /// 认证请求清理计划 |> 清理旧认证请求的定时任务 Cron 表达式。
        /// 默认每分钟。留空以禁用此任务。
        auth_request_purge_schedule:   String, false,  def,    "30 * * * * *".to_owned();
        /// Duo 认证上下文清理计划 |> 清理数据库中过期 Duo 上下文的定时任务 Cron 表达式。如果 Duo 多因素认证被禁用或设置为使用旧版 iframe 提示，则不起作用。
        /// 默认每分钟一次。留空以禁用此任务。
        duo_context_purge_schedule:   String, false,  def,    "30 * * * * *".to_owned();
        /// 清理未完成的 SSO 认证 |> 清理因 SSO 登录未完成而留在数据库中的认证信息的定时任务 Cron 表达式。
        /// 默认每天。留空以禁用此任务。
        purge_incomplete_sso_auth: String, false,  def,   "0 20 0 * * *".to_owned();
    },

    /// 常规设置
    settings {
        /// 域名 URL |> 需要设置为访问服务器所用的 URL，包括 'http[s]://'
        /// 以及非默认端口。某些服务器功能在此值未设置时无法正常工作
        domain:                 String, true,   def,    "http://localhost".to_owned();
        /// 域名已设置 |> 指示域名是否由管理员设置。否则将使用默认值。
        domain_set:             bool,   false,  def,    false;
        /// 域名来源 |> 域名 URL 的来源（在 https://example.com:8443/path 中，https://example.com:8443 是来源）
        domain_origin:          String, false,  auto,   |c| extract_url_origin(&c.domain);
        /// 域名路径 |> 域名 URL 的路径（在 https://example.com:8443/path 中，/path 是路径）
        domain_path:            String, false,  auto,   |c| extract_url_path(&c.domain);
        /// 启用 Web 密码库
        web_vault_enabled:      bool,   false,  def,    true;

        /// 允许 Send |> 控制用户是否被允许创建 Bitwarden Send。
        /// 此设置全局应用于所有用户。如需按组织控制，请使用组织策略中的"禁用 Send"。
        sends_allowed:          bool,   true,   def,    true;

        /// HIBP API 密钥 |> HaveIBeenPwned API 密钥，在此申请：https://haveibeenpwned.com/API/Key
        hibp_api_key:           Pass,   true,   option;

        /// 每用户附件存储限制 (KB) |> 每个用户允许的最大附件存储量（千字节）。达到此限制后，用户将无法继续上传附件。
        user_attachment_limit:  i64,    true,   option;
        /// 每组织附件存储限制 (KB) |> 每个组织允许的最大附件存储量（千字节）。达到此限制后，组织成员将无法继续上传该组织拥有的密码项的附件。
        org_attachment_limit:   i64,    true,   option;
        /// 每用户 Send 存储限制 (KB) |> 每个用户允许的最大 Send 存储量（千字节）。达到此限制后，用户将无法继续上传 Send。
        user_send_limit:   i64,    true,   option;

        /// 回收站自动删除天数 |> 自动删除回收站项目前等待的天数。
        /// 如果未设置，回收站项目不会自动删除。此设置全局生效，请确保告知所有用户任何更改。
        trash_auto_delete_days: i64,    true,   option;

        /// 未完成双重验证时间限制 |> 在启用了双重验证的登录被视为未完成之前等待的分钟数，
        /// 这将触发一封电子邮件通知。未完成的双重验证登录是指已输入正确主密码但未完成所需双重验证步骤的登录，
        /// 这可能表明主密码已泄露。设置为 0 以禁用此检查。
        /// 此设置全局应用于所有用户。
        incomplete_2fa_time_limit: i64, true,   def,    3;

        /// 禁用图标下载 |> 设置为 true 以禁用内部图标服务中的图标下载。
        /// 这仍会提供 $ICON_CACHE_FOLDER 中已有的图标，而不会生成任何外部网络请求。$ICON_CACHE_TTL 也必须设置为 0；否则，现有图标最终会删除，但不会重新下载。
        disable_icon_download:  bool,   true,   def,    false;
        /// 允许新用户注册 |> 控制新用户是否可以注册。即使禁用，管理员仍可以邀请用户
        signups_allowed:        bool,   true,   def,    true;
        /// 注册需要邮箱验证。新版客户端将在注册时要求验证。旧版客户端将阻止登录直到邮箱地址被验证
        signups_verify:         bool,   true,   def,    false;
        /// 如果注册需要邮箱验证，在较长时间未发送时自动重新发送验证邮件（单位：秒）
        signups_verify_resend_time: u64, true,  def,    3_600;
        /// 如果注册需要邮箱验证，限制登录尝试时自动发送的邮件数量（0 表示无限制）
        signups_verify_resend_limit: u32, true, def,    6;
        /// 邮箱域名白名单 |> 仅允许此逗号分隔的域名列表中的用户注册，即使其他情况下已禁用注册
        signups_domains_whitelist: String, true, def,   String::new();
        /// 启用事件日志 |> 为组织启用事件日志记录。
        org_events_enabled:     bool,   false,  def,    false;
        /// 允许创建组织的用户 |> 仅允许此逗号分隔的用户邮箱列表创建组织。
        /// 留空或填 'all' 表示所有用户都可以创建组织；'none' 表示没有用户可以创建组织。
        org_creation_users:     String, true,   def,    String::new();
        /// 允许邀请 |> 控制即使已禁用注册，组织管理员是否仍可邀请用户
        invitations_allowed:    bool,   true,   def,    true;
        /// 邀请令牌过期时间（小时） |> 组织邀请令牌、紧急访问邀请令牌、邮箱验证令牌和删除请求令牌过期的倒计时（必须至少为 1）
        invitation_expiration_hours: u32, false, def, 120;
        /// 启用紧急访问 |> 控制用户是否可以为他们的账户启用紧急访问。此设置全局应用于所有用户。
        emergency_access_allowed:    bool,   true,   def,    true;
        /// 允许更改邮箱 |> 控制用户是否可以更改他们的邮箱。此设置全局应用于所有用户。
        email_change_allowed:    bool,   true,   def,    true;
        /// 密码迭代次数 |> 密码哈希的服务器端迭代次数。
        /// 新用户的默认值。如果更改，现有用户将在登录时更新。
        password_iterations:    i32,    true,   def,    600_000;
        /// 允许密码提示 |> 控制用户是否可以设置或显示密码提示。此设置全局应用于所有用户。
        password_hints_allowed: bool,   true,   def,    true;
        /// 显示密码提示（了解风险！） |> 控制当 SMTP 服务未配置且允许密码提示时，是否直接在网页上显示密码提示。
        /// 不建议用于公开可访问的实例，因为这会提供对潜在敏感数据的未认证访问。
        show_password_hint:     bool,   true,   def,    false;

        /// 管理员令牌/Argon2 PHC |> 用于在此页面上进行认证的明文令牌或 Argon2 PHC 字符串。在此处更改不会使当前会话失效！
        admin_token:            Pass,   true,   option;

        /// 邀请组织名称 |> 未来自特定组织的邀请邮件中显示的名称
        invitation_org_name:    String, true,   def,    "Vaultwarden".to_owned();

        /// 事件保留天数 |> 数据库中保留事件的天数。如果未设置，事件将无限期保留。
        events_days_retain:     i64,    false,   option;
    },

    /// 高级设置
    advanced {
        /// 客户端 IP 头 |> 如果未设置，则使用远程 IP。
        /// 设置为字符串 "none"（不带引号），以禁用任何头部并直接使用远程 IP
        ip_header:              String, true,   def,    "X-Real-IP".to_owned();
        /// 内部 IP 头部属性，用于避免每次重新计算
        _ip_header_enabled:     bool,   false,  generated,    |c| &c.ip_header.trim().to_lowercase() != "none";
        /// 图标服务 |> 预定义的图标服务有：internal、bitwarden、duckduckgo、google。
        /// 要指定自定义图标服务，请设置一个恰好包含一个 `{}` 的 URL 模板，
        /// 它将被域名替换。例如：`https://icon.example.com/domain/{}`。
        /// `internal` 指 Vaultwarden 内置的图标获取实现。如果设置了外部服务，
        /// 对 Vaultwarden 的图标请求将返回 HTTP 重定向到外部服务对应的图标。
        icon_service:           String, false,  def,    "internal".to_owned();
        /// _icon_service_url
        _icon_service_url:      String, false,  generated,    |c| generate_icon_service_url(&c.icon_service);
        /// _icon_service_csp
        _icon_service_csp:      String, false,  generated,    |c| generate_icon_service_csp(&c.icon_service, &c._icon_service_url);
        /// 图标重定向代码 |> 用于重定向到外部图标服务的 HTTP 状态码。
        /// 支持的代码有 301（旧版永久）、302（旧版临时）、307（临时）和 308（永久）。
        /// 临时重定向在测试不同图标服务时很有用，但一旦确定了服务，
        /// 请考虑使用永久重定向以提高可缓存性。旧版代码目前更受 Bitwarden 客户端支持。
        icon_redirect_code:     u32,    true,   def,    302;
        /// 正向图标缓存过期时间 |> 已缓存图标被视为新鲜的秒数。超过此时间后，图标将被刷新
        icon_cache_ttl:         u64,    true,   def,    2_592_000;
        /// 负向图标缓存过期时间 |> 再次尝试下载失败的图标之前的秒数。
        icon_cache_negttl:      u64,    true,   def,    259_200;
        /// 图标下载超时 |> 停止尝试下载图标的秒数。
        icon_download_timeout:  u64,    true,   def,    10;

        /// [已弃用] 图标黑名单正则表达式 |> 请改用 `http_request_block_regex`
        icon_blacklist_regex:   String, false,   option;
        /// [已弃用] 图标黑名单非全局 IP |> 请改用 `http_request_block_non_global_ips`
        icon_blacklist_non_global_ips:  bool,   false,   def, true;

        /// 通过正则表达式阻止 HTTP 域名/IP |> 任何匹配此正则表达式的域名或 IP 都不会被内部 HTTP 客户端获取。
        /// 有助于隐藏本地网络中的其他服务器。查看 WIKI 获取更多详情
        http_request_block_regex:   String, true,   option;
        /// 阻止非全局 IP |> 启用此选项将导致内部 HTTP 客户端拒绝连接到任何非全局 IP 地址。
        /// 有助于保护内部环境安全：查看 https://en.wikipedia.org/wiki/Reserved_IP_addresses 获取将被阻止的 IP 列表
        http_request_block_non_global_ips:  bool,   true,   auto, |c| c.icon_blacklist_non_global_ips;

        /// 禁用双重验证记住功能 |> 启用此选项将强制用户每次登录都使用双重验证。
        /// 注意复选框仍会显示，但会被忽略。
        disable_2fa_remember:   bool,   true,   def,    false;

        /// 禁用验证器时间漂移代码有效 |> 启用此选项仅允许当前 TOTP 代码有效
        /// 前后 30 秒的 TOTP 代码将无效。
        authenticator_disable_time_drift: bool, true, def, false;

        /// 自定义客户端启用的功能标志 |> 这是一个逗号分隔的要启用的功能标志列表。
        experimental_client_feature_flags: String, false, def, String::new();

        /// 要求新设备邮件 |> 用户登录时需要发送邮件。
        /// 如果发送邮件失败，登录尝试将失败。
        require_device_email:   bool,   true,   def,     false;

        /// 重新加载模板（开发） |> 设置为 true 时，模板将在每次请求时重新加载。
        /// 仅在开发期间使用，因为这会降低服务器速度
        reload_templates:       bool,   true,   def,    false;
        /// 启用扩展日志
        extended_logging:       bool,   false,  def,    true;
        /// 日志时间戳格式
        log_timestamp_format:   String, true,   def,    "%Y-%m-%d %H:%M:%S.%3f".to_owned();
        /// 启用 Syslog 日志输出
        use_syslog:             bool,   false,  def,    false;
        /// 日志文件路径
        log_file:               String, false,  option;
        /// 日志级别 |> 有效值为 "trace"、"debug"、"info"、"warn"、"error" 和 "off"
        /// 对于特定模块，追加为逗号分隔的值 "info,path::to::module=debug"
        log_level:              String, false,  def,    "info".to_owned();

        /// 启用数据库 WAL |> 关闭此选项可能会导致性能下降，但在某些不支持 WAL 的特殊文件系统上使用 vaultwarden 时可能有帮助。
        /// 更改此设置前请务必阅读项目 wiki。
        enable_db_wal:          bool,   false,  def,    true;

        /// 最大数据库连接重试次数 |> 启动期间重试数据库连接的次数，每次重试间隔 1 秒，设置为 0 以无限重试
        db_connection_retries:  u32,    false,  def,    15;

        /// 获取数据库连接超时
        database_timeout:       u64,    false,  def,    30;

        /// 空闲数据库连接关闭前的超时秒数
        database_idle_timeout:  u64,    false, def,     600;

        /// 数据库连接最大池大小
        database_max_conns:     u32,    false,  def,    10;

        /// 数据库连接最小池大小
        database_min_conns:     u32,    false,  def,    2;

        /// 数据库连接初始化 |> 创建新数据库连接时运行的 SQL 语句，主要用于连接范围的 pragma。如果为空，则使用数据库特定的默认值。
        database_conn_init:     String, false,  def,    String::new();

        /// 绕过管理页面安全（了解风险！） |> 禁用管理页面的管理员令牌，以便你可以在前面使用自己的认证
        disable_admin_token:    bool,   false,  def,    false;

        /// 允许的 iframe 祖先（了解风险！） |> 允许其他域名将 Web 密码库嵌入 iframe，对于嵌入安全内网很有用
        allowed_iframe_ancestors: String, true, def,    String::new();

        /// 允许的 connect-src（了解风险！） |> 允许其他域名通过脚本接口（如转发邮件别名功能）加载的 URL
        allowed_connect_src:      String, true, def,    String::new();

        /// 登录请求间隔秒数 |> 同一 IP 地址的登录和双重验证请求之间的平均秒数，超过此值将触发速率限制
        login_ratelimit_seconds:       u64, false, def, 60;
        /// 登录请求最大突发大小 |> 允许最多此大小的请求突发，同时保持 `login_ratelimit_seconds` 指示的平均值。注意这同时适用于登录和双重验证，因此建议允许至少 2 的突发大小
        login_ratelimit_max_burst:     u32, false, def, 10;

        /// 管理员登录请求间隔秒数 |> 同一 IP 地址的管理员请求之间的平均秒数，超过此值将触发速率限制
        admin_ratelimit_seconds:       u64, false, def, 300;
        /// 管理员登录请求最大突发大小 |> 允许最多此大小的请求突发，同时保持 `admin_ratelimit_seconds` 指示的平均值
        admin_ratelimit_max_burst:     u32, false, def, 3;

        /// 管理员会话生命周期 |> 设置管理员会话的生命周期（单位：分钟）。
        admin_session_lifetime:        i64, true,  def, 20;

        /// 启用组（测试版！）（了解风险！） |> 为组织启用组支持（目前存在已知问题！）。
        org_groups_enabled:            bool, false, def, false;

        /// 增加笔记大小限制（了解风险！） |> 将安全笔记大小限制设置为 100_000 而不是默认的 10_000。
        /// 警告：这可能会导致客户端问题。导出的数据也无法在 Bitwarden 服务器上使用！
        increase_note_size_limit:      bool,  true,  def, false;
        /// 生成的 max_note_size 值，以防止每次检查时进行 if..else 匹配
        _max_note_size:                usize, false, generated, |c| if c.increase_note_size_limit {100_000} else {10_000};

        /// 强制重置密码策略启用单一组织 |> 在设置重置密码策略之前强制启用单一组织策略
        /// Bitwarden 默认强制执行此操作。在 Vaultwarden 中，我们鼓励使用多个组织，因为组功能尚不可用。
        /// 设置为 true 将在启用重置密码策略之前强制启用单一组织策略。
        enforce_single_org_with_reset_pw_policy: bool, false, def, false;

        /// 优先 IPv6 (AAAA) 解析 |> 此设置配置 DNS 解析器优先解析 IPv6，如果不可用则尝试 IPv4
        /// 这在仅 IPv6 的环境中可能很有用。
        dns_prefer_ipv6: bool, true, def, false;
    },

    /// OpenID Connect SSO 设置
    sso {
        /// 已启用
        sso_enabled:                    bool,   true,   def,    false;
        /// 仅 SSO 登录 |> 禁用邮箱+主密码登录
        sso_only:                       bool,   true,   def,    false;
        /// 允许邮箱关联 |> 基于邮箱关联现有非 SSO 用户
        sso_signups_match_email:        bool,   true,   def,    true;
        /// 允许未知邮箱验证状态 |> 在 `SSO_SIGNUPS_MATCH_EMAIL=true` 时允许此选项可能存在账户接管风险。
        sso_allow_unknown_email_verification: bool, true, def, false;
        /// 客户端 ID
        sso_client_id:                  String, true,   def,    String::new();
        /// 客户端密钥
        sso_client_secret:              Pass,   true,   def,    String::new();
        /// 授权服务器 |> OIDC 提供者发现端点的基础 URL（不含 `/.well-known/openid-configuration`）
        sso_authority:                  String, true,   def,    String::new();
        /// 授权请求范围 |> 列出所需的范围（`openid` 是隐含的）
        sso_scopes:                     String, true,  def,   "email profile".to_owned();
        /// 授权请求额外参数
        sso_authorize_extra_params:     String, true,  def,    String::new();
        /// 在授权流程中使用 PKCE
        sso_pkce:                       bool,   true,   def,    true;
        /// 额外受信任的 Id token 受众正则表达式 |> 默认仅 client_id 受信任。
        sso_audience_trusted:           String, true,  option;
        /// 回调路径 |> 从域名生成。
        sso_callback_path:              String, true,  generated, |c| generate_sso_callback_path(&c.domain);
        /// 可选 SSO 主密码策略 |> 示例格式：'{"enforceOnLogin":false,"minComplexity":3,"minLength":12,"requireLower":false,"requireNumbers":false,"requireSpecial":false,"requireUpper":false}'
        sso_master_password_policy:     String, true,  option;
        /// 仅将 SSO 用于认证而非会话生命周期 |> 使用默认 Vaultwarden 会话生命周期（空闲刷新令牌有效期 30 天）
        sso_auth_only_not_session:      bool,   true,   def,    false;
        /// 发现端点客户端缓存 |> 持续时间（秒）（0 或更小以禁用）。更多详情：https://github.com/dani-garcia/vaultwarden/wiki/Enabling-SSO-support-using-OpenId-Connect#client-cache
        sso_client_cache_expiration:    u64,    true,   def,    0;
        /// 记录所有令牌 |> 需要 `LOG_LEVEL=debug` 或 `LOG_LEVEL=info,vaultwarden::sso=debug`
        sso_debug_tokens:               bool,   true,   def,    false;
    },

    /// Yubikey 设置
    yubico: _enable_yubico {
        /// 已启用
        _enable_yubico:         bool,   true,   def,     true;
        /// 客户端 ID
        yubico_client_id:       String, true,   option;
        /// 密钥
        yubico_secret_key:      Pass,   true,   option;
        /// 服务器
        yubico_server:          String, true,   option;
    },

    /// 全局 Duo 设置（注意用户可覆盖）
    duo: _enable_duo {
        /// 已启用
        _enable_duo:            bool,   true,   def,     true;
        /// 尝试使用已弃用的基于 iframe 的传统提示（Duo WebSDK 2）
        duo_use_iframe:         bool,   false,  def,     false;
        /// 客户端 ID
        duo_ikey:               String, true,   option;
        /// 客户端密钥
        duo_skey:               Pass,   true,   option;
        /// 主机
        duo_host:               String, true,   option;
        /// 应用密钥（自动生成）
        _duo_akey:              Pass,   false,  option;
    },

    /// SMTP 邮件设置
    smtp: _enable_smtp {
        /// 已启用
        _enable_smtp:                  bool,   true,   def,     true;
        /// 使用 Sendmail |> 是否通过 `sendmail` 命令发送邮件
        use_sendmail:                  bool,   true,   def,     false;
        /// Sendmail 命令 |> 使用哪个 sendmail 命令。如果未指定，则使用 $PATH 中找到的命令。
        sendmail_command:              String, false,  option;
        /// 主机
        smtp_host:                     String, true,   option;
        /// 已弃用 smtp_ssl |> 已弃用 - 请使用 SMTP_SECURITY
        smtp_ssl:                      bool,   false,  option;
        /// 已弃用 smtp_explicit_tls |> 已弃用 - 请使用 SMTP_SECURITY
        smtp_explicit_tls:             bool,   false,  option;
        /// 安全 SMTP |> ("starttls", "force_tls", "off") 启用安全连接。默认 "starttls"（显式 - 端口 587 或 25），"force_tls"（隐式 - 端口 465）或 "off"（无加密）
        smtp_security:                 String, true,   auto,    |c| smtp_convert_deprecated_ssl_options(c.smtp_ssl, c.smtp_explicit_tls); // TODO: After deprecation make it `def, "starttls".to_string()`
        /// 端口
        smtp_port:                     u16,    true,   auto,    |c| if c.smtp_security == *"force_tls" {465} else if c.smtp_security == *"starttls" {587} else {25};
        /// 发件地址
        smtp_from:                     String, true,   def,     String::new();
        /// 发件人名称
        smtp_from_name:                String, true,   def,     "Vaultwarden".to_owned();
        /// 用户名
        smtp_username:                 String, true,   option;
        /// 密码
        smtp_password:                 Pass,   true,   option;
        /// SMTP 认证机制 |> SSL 默认为 "Plain" 和 "Login"，非 SSL 连接为空。可选值：["Plain", "Login", "Xoauth2"]。多个选项需用逗号 ',' 分隔。
        smtp_auth_mechanism:           String, true,   option;
        /// SMTP 连接超时 |> 停止尝试连接 SMTP 服务器的秒数
        smtp_timeout:                  u64,    true,   def,     15;
        /// HELO 期间发送的服务器名称 |> 默认应为机器的主机名，但如果触发反垃圾邮件过滤器，可能需要更改
        helo_name:                     String, true,   option;
        /// 将图片嵌入为邮件附件
        smtp_embed_images:             bool, true, def, true;
        /// _smtp_img_src
        _smtp_img_src:                 String, false, generated, |c| generate_smtp_img_src(c.smtp_embed_images, &c.domain);
        /// 启用 SMTP 调试（了解风险！） |> 危险：启用此选项将输出非常详细的 SMTP 消息。这可能包含密码和用户名等敏感信息！仅在故障排除期间启用！
        smtp_debug:                    bool,   false,  def,     false;
        /// 接受无效证书（了解风险！） |> 危险：允许无效证书。此选项会引入严重的中间人攻击漏洞！
        smtp_accept_invalid_certs:     bool,   true,   def,     false;
        /// 接受无效主机名（了解风险！） |> 危险：允许无效主机名。此选项会引入严重的中间人攻击漏洞！
        smtp_accept_invalid_hostnames: bool,   true,   def,     false;
    },

    /// 邮件双重验证设置
    email_2fa: _enable_email_2fa {
        /// 已启用 |> 禁用将阻止用户设置新的邮件双重验证和使用现有的邮件双重验证配置
        _enable_email_2fa:      bool,   true,   auto,    |c| c._enable_smtp && (c.smtp_host.is_some() || c.use_sendmail);
        /// 邮件令牌大小 |> 邮件双重验证令牌的位数（最小：6，最大：255）。注意 Bitwarden 客户端硬编码显示 6 位代码，无论此设置如何。
        email_token_size:       u8,     true,   def,      6;
        /// 令牌过期时间 |> 令牌有效的最大秒数。用户必须在此时间内打开邮件客户端并复制令牌。
        email_expiration_time:  u64,    true,   def,      600;
        /// 最大尝试次数 |> 邮件令牌重置前的最大尝试次数，之后需要发送新邮件
        email_attempts_limit:   u64,    true,   def,      3;
        /// 注册时设置邮件双重验证 |> 无论任何组织策略，注册时都设置邮件双重验证提供者
        email_2fa_enforce_on_verified_invite: bool,   true,   def,      false;
        /// 自动启用双重验证（了解风险！） |> 需要时自动将邮件双重验证设置为备用提供者
        email_2fa_auto_fallback: bool,  true,   def,      false;
    },
}

fn validate_config(cfg: &ConfigItems, on_update: bool) -> Result<(), Error> {
    // Validate connection URL is valid and DB feature is enabled
    #[cfg(sqlite)]
    {
        use crate::db::DbConnType;
        let url = &cfg.database_url;
        if DbConnType::from_url(url)? == DbConnType::Sqlite {
            let file_path = url.strip_prefix("sqlite://").unwrap_or(url);
            if file_path.contains('/') {
                let path = std::path::Path::new(file_path);
                if let Some(parent) = path.parent()
                    && !parent.is_dir()
                {
                    err!(format!(
                        "SQLite database directory `{}` does not exist or is not a directory",
                        parent.display()
                    ));
                }
            }
        }
    }

    if cfg.password_iterations < 100_000 {
        err!("PASSWORD_ITERATIONS should be at least 100000 or higher. The default is 600000!");
    }

    let limit = 256;
    if cfg.database_max_conns < 1 || cfg.database_max_conns > limit {
        err!(format!("`DATABASE_MAX_CONNS` contains an invalid value. Ensure it is between 1 and {limit}.",));
    }

    if cfg.database_min_conns < 1 || cfg.database_min_conns > limit {
        err!(format!("`DATABASE_MIN_CONNS` contains an invalid value. Ensure it is between 1 and {limit}.",));
    }

    if cfg.database_min_conns > cfg.database_max_conns {
        err!("`DATABASE_MIN_CONNS` must be smaller than or equal to `DATABASE_MAX_CONNS`.");
    }

    if let Some(log_file) = &cfg.log_file
        && std::fs::OpenOptions::new().append(true).create(true).open(log_file).is_err()
    {
        err!("Unable to write to log file", log_file);
    }

    let dom = cfg.domain.to_lowercase();
    if !dom.starts_with("http://") && !dom.starts_with("https://") {
        err!(
            "DOMAIN variable needs to contain the protocol (http, https). Use 'http[s]://bw.example.com' instead of 'bw.example.com'"
        );
    }

    let connect_src = cfg.allowed_connect_src.to_lowercase();
    for url in connect_src.split_whitespace() {
        if !url.starts_with("https://") || Url::parse(url).is_err() {
            err!(
                "ALLOWED_CONNECT_SRC variable contains one or more invalid URLs. Only FQDN's starting with https are allowed"
            );
        }
    }

    let whitelist = &cfg.signups_domains_whitelist;
    if !whitelist.is_empty() && whitelist.split(',').any(|d| d.trim().is_empty()) {
        err!("`SIGNUPS_DOMAINS_WHITELIST` contains empty tokens");
    }

    let org_creation_users = cfg.org_creation_users.trim().to_lowercase();
    if !(org_creation_users.is_empty() || org_creation_users == "all" || org_creation_users == "none")
        && org_creation_users.split(',').any(|u| !u.contains('@'))
    {
        err!("`ORG_CREATION_USERS` contains invalid email addresses");
    }

    if let Some(ref token) = cfg.admin_token
        && token.trim().is_empty()
        && !cfg.disable_admin_token
    {
        println!("[WARNING] `ADMIN_TOKEN` is enabled but has an empty value, so the admin page will be disabled.");
        println!("[WARNING] To enable the admin page without a token, use `DISABLE_ADMIN_TOKEN`.");
    }

    if cfg.push_enabled && (cfg.push_installation_id == String::new() || cfg.push_installation_key == String::new()) {
        err!(
            "Misconfigured Push Notification service\n\
            ########################################################################################\n\
            # It looks like you enabled Push Notification feature, but didn't configure it         #\n\
            # properly. Make sure the installation id and key from https://bitwarden.com/host are  #\n\
            # added to your configuration.                                                         #\n\
            ########################################################################################\n"
        )
    }

    if cfg.push_enabled {
        let push_relay_uri = cfg.push_relay_uri.to_lowercase();
        if !push_relay_uri.starts_with("https://") {
            err!("`PUSH_RELAY_URI` must start with 'https://'.")
        }

        if Url::parse(&push_relay_uri).is_err() {
            err!("Invalid URL format for `PUSH_RELAY_URI`.");
        }

        let push_identity_uri = cfg.push_identity_uri.to_lowercase();
        if !push_identity_uri.starts_with("https://") {
            err!("`PUSH_IDENTITY_URI` must start with 'https://'.")
        }

        if Url::parse(&push_identity_uri).is_err() {
            err!("Invalid URL format for `PUSH_IDENTITY_URI`.");
        }
    }

    let invalid_flags = parse_experimental_client_feature_flags(
        &cfg.experimental_client_feature_flags,
        &FeatureFlagFilter::InvalidOnly,
    );
    if !invalid_flags.is_empty() {
        let feature_flags_error = format!(
            "Unrecognized experimental client feature flags: {invalid_flags:?}.\n\
                     Please ensure all feature flags are spelled correctly and that they are supported in this version.\n\
                     Supported flags: {SUPPORTED_FEATURE_FLAGS:?}\n"
        );
        if on_update {
            err!(feature_flags_error);
        }
        println!("[WARNING] {feature_flags_error}");
    }

    #[expect(clippy::items_after_statements, reason = "Keep this close to where it is used")]
    const MAX_FILESIZE_KB: i64 = i64::MAX >> 10;

    if let Some(limit) = cfg.user_attachment_limit
        && !(0i64..=MAX_FILESIZE_KB).contains(&limit)
    {
        err!("`USER_ATTACHMENT_LIMIT` is out of bounds");
    }

    if let Some(limit) = cfg.org_attachment_limit
        && !(0i64..=MAX_FILESIZE_KB).contains(&limit)
    {
        err!("`ORG_ATTACHMENT_LIMIT` is out of bounds");
    }

    if let Some(limit) = cfg.user_send_limit
        && !(0i64..=MAX_FILESIZE_KB).contains(&limit)
    {
        err!("`USER_SEND_LIMIT` is out of bounds");
    }

    if cfg._enable_duo
        && (cfg.duo_host.is_some() || cfg.duo_ikey.is_some() || cfg.duo_skey.is_some())
        && !(cfg.duo_host.is_some() && cfg.duo_ikey.is_some() && cfg.duo_skey.is_some())
    {
        err!("All Duo options need to be set for global Duo support")
    }

    if cfg.sso_enabled {
        if cfg.sso_client_id.is_empty() || cfg.sso_client_secret.is_empty() || cfg.sso_authority.is_empty() {
            err!("`SSO_CLIENT_ID`, `SSO_CLIENT_SECRET` and `SSO_AUTHORITY` must be set for SSO support")
        }

        validate_internal_sso_issuer_url(&cfg.sso_authority)?;
        validate_internal_sso_redirect_url(&cfg.sso_callback_path)?;
        validate_sso_master_password_policy(cfg.sso_master_password_policy.as_ref())?;
    }

    if cfg._enable_yubico {
        if cfg.yubico_client_id.is_some() != cfg.yubico_secret_key.is_some() {
            err!("Both `YUBICO_CLIENT_ID` and `YUBICO_SECRET_KEY` must be set for Yubikey OTP support")
        }

        if let Some(yubico_server) = &cfg.yubico_server {
            let yubico_server = yubico_server.to_lowercase();
            if !yubico_server.starts_with("https://") {
                err!(
                    "`YUBICO_SERVER` must be a valid URL and start with 'https://'. Either unset this variable or provide a valid URL."
                )
            }
        }
    }

    if cfg._enable_smtp {
        match cfg.smtp_security.as_str() {
            "off" | "starttls" | "force_tls" => (),
            _ => err!(
                "`SMTP_SECURITY` is invalid. It needs to be one of the following options: starttls, force_tls or off"
            ),
        }

        if cfg.use_sendmail {
            let command = cfg.sendmail_command.clone().unwrap_or_else(|| format!("sendmail{EXE_SUFFIX}"));

            let mut path = std::path::PathBuf::from(&command);
            // Check if we can find the sendmail command to execute when no absolute path is given
            if !path.is_absolute() {
                let Ok(which_path) = which::which(&command) else {
                    err!(format!("sendmail command {command} not found in $PATH"))
                };
                path = which_path;
            }

            match path.metadata() {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    err!(format!("sendmail command not found at `{path:?}`"))
                }
                Err(err) => {
                    err!(format!("failed to access sendmail command at `{path:?}`: {err}"))
                }
                Ok(metadata) => {
                    if metadata.is_dir() {
                        err!(format!("sendmail command at `{path:?}` isn't a directory"));
                    }

                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if !metadata.permissions().mode() & 0o111 != 0 {
                            err!(format!("sendmail command at `{path:?}` isn't executable"));
                        }
                    }
                }
            }
        } else {
            if cfg.smtp_host.is_some() == cfg.smtp_from.is_empty() {
                err!("Both `SMTP_HOST` and `SMTP_FROM` need to be set for email support without `USE_SENDMAIL`")
            }

            if cfg.smtp_username.is_some() != cfg.smtp_password.is_some() {
                err!(
                    "Both `SMTP_USERNAME` and `SMTP_PASSWORD` need to be set to enable email authentication without `USE_SENDMAIL`"
                )
            }
        }

        if (cfg.smtp_host.is_some() || cfg.use_sendmail) && !is_valid_email(&cfg.smtp_from) {
            err!(format!("SMTP_FROM '{}' is not a valid email address", cfg.smtp_from))
        }

        if cfg._enable_email_2fa && cfg.email_token_size < 6 {
            err!("`EMAIL_TOKEN_SIZE` has a minimum size of 6")
        }
    }

    if cfg._enable_email_2fa && !(cfg.smtp_host.is_some() || cfg.use_sendmail) {
        err!("To enable email 2FA, a mail transport must be configured")
    }

    if !cfg._enable_email_2fa && cfg.email_2fa_enforce_on_verified_invite {
        err!("To enforce email 2FA on verified invitations, email 2fa has to be enabled!");
    }
    if !cfg._enable_email_2fa && cfg.email_2fa_auto_fallback {
        err!("To use email 2FA as automatic fallback, email 2fa has to be enabled!");
    }

    // Check if the HTTP request block regex is valid
    if let Some(ref r) = cfg.http_request_block_regex {
        let validate_regex = regex::Regex::new(r);
        match validate_regex {
            Ok(_) => (),
            Err(e) => err!(format!("`HTTP_REQUEST_BLOCK_REGEX` is invalid: {e:#?}")),
        }
    }

    // Check if the icon service is valid
    let icon_service = cfg.icon_service.as_str();
    match icon_service {
        "internal" | "bitwarden" | "duckduckgo" | "google" => (),
        _ => {
            if !icon_service.starts_with("http") {
                err!(format!("Icon service URL `{icon_service}` must start with \"http\""))
            }
            match icon_service.matches("{}").count() {
                1 => (), // nominal
                0 => err!(format!("Icon service URL `{icon_service}` has no placeholder \"{{}}\"")),
                _ => err!(format!("Icon service URL `{icon_service}` has more than one placeholder \"{{}}\"")),
            }
        }
    }

    // Check if the icon redirect code is valid
    match cfg.icon_redirect_code {
        301 | 302 | 307 | 308 => (),
        _ => err!("Only HTTP 301/302 and 307/308 redirects are supported"),
    }

    if cfg.invitation_expiration_hours < 1 {
        err!("`INVITATION_EXPIRATION_HOURS` has a minimum duration of 1 hour")
    }

    // Validate schedule crontab format
    if !cfg.send_purge_schedule.is_empty() && cfg.send_purge_schedule.parse::<Schedule>().is_err() {
        err!("`SEND_PURGE_SCHEDULE` is not a valid cron expression")
    }

    if !cfg.trash_purge_schedule.is_empty() && cfg.trash_purge_schedule.parse::<Schedule>().is_err() {
        err!("`TRASH_PURGE_SCHEDULE` is not a valid cron expression")
    }

    if !cfg.incomplete_2fa_schedule.is_empty() && cfg.incomplete_2fa_schedule.parse::<Schedule>().is_err() {
        err!("`INCOMPLETE_2FA_SCHEDULE` is not a valid cron expression")
    }

    if !cfg.emergency_notification_reminder_schedule.is_empty()
        && cfg.emergency_notification_reminder_schedule.parse::<Schedule>().is_err()
    {
        err!("`EMERGENCY_NOTIFICATION_REMINDER_SCHEDULE` is not a valid cron expression")
    }

    if !cfg.emergency_request_timeout_schedule.is_empty()
        && cfg.emergency_request_timeout_schedule.parse::<Schedule>().is_err()
    {
        err!("`EMERGENCY_REQUEST_TIMEOUT_SCHEDULE` is not a valid cron expression")
    }

    if !cfg.event_cleanup_schedule.is_empty() && cfg.event_cleanup_schedule.parse::<Schedule>().is_err() {
        err!("`EVENT_CLEANUP_SCHEDULE` is not a valid cron expression")
    }

    if !cfg.auth_request_purge_schedule.is_empty() && cfg.auth_request_purge_schedule.parse::<Schedule>().is_err() {
        err!("`AUTH_REQUEST_PURGE_SCHEDULE` is not a valid cron expression")
    }

    if !cfg.disable_admin_token {
        match cfg.admin_token.as_ref() {
            Some(t) if t.starts_with("$argon2") => {
                if let Err(e) = argon2::password_hash::PasswordHash::new(t) {
                    err!(format!("The configured Argon2 PHC in `ADMIN_TOKEN` is invalid: '{e}'"))
                }
            }
            Some(_) => {
                println!(
                    "[NOTICE] You are using a plain text `ADMIN_TOKEN` which is insecure.\n\
                Please generate a secure Argon2 PHC string by using `vaultwarden hash` or `argon2`.\n\
                See: https://github.com/dani-garcia/vaultwarden/wiki/Enabling-admin-page#secure-the-admin_token\n"
                );
            }
            _ => {}
        }
    }

    if cfg.increase_note_size_limit {
        println!("[WARNING] Secure Note size limit is increased to 100_000!");
        println!("[WARNING] This could cause issues with clients. Also exports will not work on Bitwarden servers!.");
    }
    Ok(())
}

fn validate_internal_sso_issuer_url(sso_authority: &String) -> Result<openidconnect::IssuerUrl, Error> {
    match openidconnect::IssuerUrl::new(sso_authority.clone()) {
        Err(err) => err!(format!("Invalid sso_authority URL ({sso_authority}): {err}")),
        Ok(issuer_url) => Ok(issuer_url),
    }
}

fn validate_internal_sso_redirect_url(sso_callback_path: &String) -> Result<openidconnect::RedirectUrl, Error> {
    match openidconnect::RedirectUrl::new(sso_callback_path.clone()) {
        Err(err) => err!(format!("Invalid sso_callback_path ({sso_callback_path} built using `domain`) URL: {err}")),
        Ok(redirect_url) => Ok(redirect_url),
    }
}

fn validate_sso_master_password_policy(
    sso_master_password_policy: Option<&String>,
) -> Result<Option<serde_json::Value>, Error> {
    let policy = sso_master_password_policy.as_ref().map(|mpp| serde_json::from_str::<serde_json::Value>(mpp));

    match policy {
        None => Ok(None),
        Some(Ok(jsobject @ serde_json::Value::Object(_))) => Ok(Some(jsobject)),
        Some(Ok(_)) => err!("Invalid sso_master_password_policy: parsed value is not a JSON object"),
        Some(Err(error)) => {
            err!(format!("Invalid sso_master_password_policy ({error}), Ensure that it's correctly escaped with ''"))
        }
    }
}

/// Extracts an RFC 6454 web origin from a URL.
fn extract_url_origin(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) => u.origin().ascii_serialization(),
        Err(e) => {
            println!("Error validating domain: {e}");
            String::new()
        }
    }
}

/// Extracts the path from a URL.
/// All trailing '/' chars are trimmed, even if the path is a lone '/'.
fn extract_url_path(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) => u.path().trim_end_matches('/').to_owned(),
        Err(_) => {
            // We already print it in the method above, no need to do it again
            String::new()
        }
    }
}

fn generate_smtp_img_src(embed_images: bool, domain: &str) -> String {
    if embed_images {
        "cid:".to_owned()
    } else {
        // normalize base_url
        let base_url = domain.trim_end_matches('/');
        format!("{base_url}/vw_static/")
    }
}

fn generate_sso_callback_path(domain: &str) -> String {
    // normalize base_url
    let base_url = domain.trim_end_matches('/');
    format!("{base_url}/identity/connect/oidc-signin")
}

/// Generate the correct URL for the icon service.
/// This will be used within icons.rs to call the external icon service.
fn generate_icon_service_url(icon_service: &str) -> String {
    match icon_service {
        "internal" => String::new(),
        "bitwarden" => "https://icons.bitwarden.net/{}/icon.png".to_owned(),
        "duckduckgo" => "https://icons.duckduckgo.com/ip3/{}.ico".to_owned(),
        "google" => "https://www.google.com/s2/favicons?domain={}&sz=32".to_owned(),
        _ => icon_service.to_owned(),
    }
}

/// Generate the CSP string needed to allow redirected icon fetching
fn generate_icon_service_csp(icon_service: &str, icon_service_url: &str) -> String {
    // We split on the first '{', since that is the variable delimiter for an icon service URL.
    // Everything up until the first '{' should be fixed and can be used as an CSP string.
    let csp_string = match icon_service_url.split_once('{') {
        Some((c, _)) => c.to_owned(),
        None => String::new(),
    };

    // Because Google does a second redirect to there gstatic.com domain, we need to add an extra csp string.
    match icon_service {
        "google" => csp_string + " https://*.gstatic.com/favicon",
        _ => csp_string,
    }
}

/// Convert the old SMTP_SSL and SMTP_EXPLICIT_TLS options
fn smtp_convert_deprecated_ssl_options(smtp_ssl: Option<bool>, smtp_explicit_tls: Option<bool>) -> String {
    if smtp_explicit_tls.is_some() || smtp_ssl.is_some() {
        println!("[DEPRECATED]: `SMTP_SSL` or `SMTP_EXPLICIT_TLS` is set. Please use `SMTP_SECURITY` instead.");
    }
    if smtp_explicit_tls.is_some() && smtp_explicit_tls.unwrap() {
        return "force_tls".to_owned();
    } else if smtp_ssl.is_some() && !smtp_ssl.unwrap() {
        return "off".to_owned();
    }
    // Return the default `starttls` in all other cases
    "starttls".to_owned()
}

pub enum PathType {
    Data,
    IconCache,
    Attachments,
    Sends,
    RsaKey,
}

// Official available feature flags can be found here:
// Server (v2026.2.1): https://github.com/bitwarden/server/blob/0e42725d0837bd1c0dabd864ff621a579959744b/src/Core/Constants.cs#L135
// Client (v2026.2.1): https://github.com/bitwarden/clients/blob/f96380c3138291a028bdd2c7a5fee540d5c98ba5/libs/common/src/enums/feature-flag.enum.ts#L12
// Android (v2026.2.1): https://github.com/bitwarden/android/blob/6902c19c0093fa476bbf74ccaa70c9f14afbb82f/core/src/main/kotlin/com/bitwarden/core/data/manager/model/FlagKey.kt#L31
// iOS (v2026.2.1): https://github.com/bitwarden/ios/blob/cdd9ba1770ca2ffc098d02d12cc3208e3a830454/BitwardenShared/Core/Platform/Models/Enum/FeatureFlag.swift#L7
pub const SUPPORTED_FEATURE_FLAGS: &[&str] = &[
    // Architecture
    "desktop-ui-migration-milestone-1",
    "desktop-ui-migration-milestone-2",
    "desktop-ui-migration-milestone-3",
    "desktop-ui-migration-milestone-4",
    // Auth Team
    "pm-5594-safari-account-switching",
    // Autofill Team
    "ssh-agent",
    "ssh-agent-v2",
    // Key Management Team
    "ssh-key-vault-item",
    "pm-25373-windows-biometrics-v2",
    "pm-26340-linux-biometrics-v2",
    // Mobile Team
    "anon-addy-self-host-alias",
    "simple-login-self-host-alias",
    "mutual-tls",
    "cxp-import-mobile",
    "cxp-export-mobile",
    // Platform Team
    "pm-30529-webauthn-related-origins",
];

impl Config {
    pub async fn load() -> Result<Self, Error> {
        // Loading from env and file
        let env = ConfigBuilder::from_env();
        let usr = ConfigBuilder::from_file().await.unwrap_or_default();

        // Create merged config, config file overwrites env
        let mut overrides = Vec::new();
        let builder = env.merge(&usr, true, &mut overrides);

        // Fill any missing with defaults
        let config = builder.build();
        if !SKIP_CONFIG_VALIDATION.load(Ordering::Relaxed) {
            validate_config(&config, false)?;
        }

        Ok(Config {
            inner: RwLock::new(Inner {
                rocket_shutdown_handle: None,
                templates: load_templates(&config.templates_folder),
                config,
                _env: env,
                _usr: usr,
                _overrides: overrides,
            }),
        })
    }

    pub async fn update_config(&self, other: ConfigBuilder, ignore_non_editable: bool) -> Result<(), Error> {
        // Remove default values
        //let builder = other.remove(&self.inner.read().unwrap()._env);

        // TODO: Remove values that are defaults, above only checks those set by env and not the defaults
        let mut builder = other;

        // Remove values that are not editable
        if ignore_non_editable {
            builder.clear_non_editable();
        }

        // Serialize now before we consume the builder
        let config_str = serde_json::to_string_pretty(&builder)?;

        // Prepare the combined config
        let mut overrides = Vec::new();
        let config = {
            let env = &self.inner.read().unwrap()._env;
            env.merge(&builder, false, &mut overrides).build()
        };
        validate_config(&config, true)?;

        // Save both the user and the combined config
        {
            let mut writer = self.inner.write().unwrap();
            writer.config = config;
            writer._usr = builder;
            writer._overrides = overrides;
        }

        //Save to file
        let operator = storage::operator_for_path(&CONFIG_FILE_PARENT_DIR)?;
        operator.write(&CONFIG_FILENAME, config_str).await?;

        Ok(())
    }

    async fn update_config_partial(&self, other: ConfigBuilder) -> Result<(), Error> {
        let builder = {
            let usr = &self.inner.read().unwrap()._usr;
            let mut overrides = Vec::new();
            usr.merge(&other, false, &mut overrides)
        };
        self.update_config(builder, false).await
    }

    /// Tests whether an email's domain is allowed. A domain is allowed if it
    /// is in signups_domains_whitelist, or if no whitelist is set (so there
    /// are no domain restrictions in effect).
    pub fn is_email_domain_allowed(&self, email: &str) -> bool {
        let e: Vec<&str> = email.rsplitn(2, '@').collect();
        if e.len() != 2 || e[0].is_empty() || e[1].is_empty() {
            warn!("Failed to parse email address '{email}'");
            return false;
        }
        let email_domain = e[0].to_lowercase();
        let whitelist = self.signups_domains_whitelist();

        whitelist.is_empty() || whitelist.split(',').any(|d| d.trim() == email_domain)
    }

    /// Tests whether signup is allowed for an email address, taking into
    /// account the signups_allowed and signups_domains_whitelist settings.
    pub fn is_signup_allowed(&self, email: &str) -> bool {
        if self.signups_domains_whitelist().is_empty() {
            self.signups_allowed()
        } else {
            // The whitelist setting overrides the signups_allowed setting.
            self.is_email_domain_allowed(email)
        }
    }

    // The registration link should be hidden if
    //  - Signup is not allowed and email whitelist is empty unless mail is disabled and invitations are allowed
    //  - The SSO is activated and password login is disabled.
    pub fn is_signup_disabled(&self) -> bool {
        (!self.signups_allowed()
            && self.signups_domains_whitelist().is_empty()
            && (self.mail_enabled() || !self.invitations_allowed()))
            || (self.sso_enabled() && self.sso_only())
    }

    /// Tests whether the specified user is allowed to create an organization.
    pub fn is_org_creation_allowed(&self, email: &str) -> bool {
        let users = self.org_creation_users();
        if users.is_empty() || users == "all" {
            true
        } else if users == "none" {
            false
        } else {
            let email = email.to_lowercase();
            users.split(',').any(|u| u.trim() == email)
        }
    }

    pub async fn delete_user_config(&self) -> Result<(), Error> {
        let operator = storage::operator_for_path(&CONFIG_FILE_PARENT_DIR)?;
        operator.delete(&CONFIG_FILENAME).await?;

        // Empty user config
        let usr = ConfigBuilder::default();

        // Config now is env + defaults
        let config = {
            let env = &self.inner.read().unwrap()._env;
            env.build()
        };

        // Save configs
        {
            let mut writer = self.inner.write().unwrap();
            writer.config = config;
            writer._usr = usr;
            writer._overrides = Vec::new();
        }

        Ok(())
    }

    pub fn private_rsa_key(&self) -> String {
        storage::with_extension(&self.rsa_key_filename(), "pem")
    }
    pub fn mail_enabled(&self) -> bool {
        let inner = &self.inner.read().unwrap().config;
        inner._enable_smtp && (inner.smtp_host.is_some() || inner.use_sendmail)
    }

    pub async fn get_duo_akey(&self) -> String {
        if let Some(akey) = self._duo_akey() {
            akey
        } else {
            let akey_s = crate::crypto::encode_random_bytes::<64>(&data_encoding::BASE64);

            // Save the new value
            let builder = ConfigBuilder {
                _duo_akey: Some(akey_s.clone()),
                ..Default::default()
            };
            self.update_config_partial(builder).await.ok();

            akey_s
        }
    }

    pub fn is_webauthn_2fa_supported(&self) -> bool {
        Url::parse(&self.domain()).expect("DOMAIN not a valid URL").domain().is_some()
    }

    /// Tests whether the admin token is set to a non-empty value.
    pub fn is_admin_token_set(&self) -> bool {
        let token = self.admin_token();

        token.is_some() && !token.unwrap().trim().is_empty()
    }

    pub fn opendal_operator_for_path_type(&self, path_type: &PathType) -> Result<opendal::Operator, Error> {
        let path = match path_type {
            PathType::Data => self.data_folder(),
            PathType::IconCache => self.icon_cache_folder(),
            PathType::Attachments => self.attachments_folder(),
            PathType::Sends => self.sends_folder(),
            PathType::RsaKey => storage::parent(&self.private_rsa_key())
                .ok_or_else(|| std::io::Error::other("Failed to get directory of RSA key file"))?,
        };

        storage::operator_for_path(&path)
    }

    pub fn render_template<T: serde::ser::Serialize>(&self, name: &str, data: &T) -> Result<String, Error> {
        if self.reload_templates() {
            warn!("RELOADING TEMPLATES");
            let hb = load_templates(CONFIG.templates_folder());
            hb.render(name, data).map_err(Into::into)
        } else {
            let hb = &self.inner.read().unwrap().templates;
            hb.render(name, data).map_err(Into::into)
        }
    }

    pub fn render_fallback_template<T: serde::ser::Serialize>(&self, name: &str, data: &T) -> Result<String, Error> {
        let hb = &self.inner.read().unwrap().templates;
        hb.render(&format!("fallback_{name}"), data).map_err(Into::into)
    }

    pub fn set_rocket_shutdown_handle(&self, handle: rocket::Shutdown) {
        self.inner.write().unwrap().rocket_shutdown_handle = Some(handle);
    }

    pub fn shutdown(&self) {
        if let Ok(mut c) = self.inner.write()
            && let Some(handle) = c.rocket_shutdown_handle.take()
        {
            handle.notify();
        }
    }

    pub fn sso_issuer_url(&self) -> Result<openidconnect::IssuerUrl, Error> {
        validate_internal_sso_issuer_url(&self.sso_authority())
    }

    pub fn sso_redirect_url(&self) -> Result<openidconnect::RedirectUrl, Error> {
        validate_internal_sso_redirect_url(&self.sso_callback_path())
    }

    pub fn sso_master_password_policy_value(&self) -> Option<serde_json::Value> {
        validate_sso_master_password_policy(self.sso_master_password_policy().as_ref()).ok().flatten()
    }

    pub fn sso_scopes_vec(&self) -> Vec<String> {
        self.sso_scopes().split_whitespace().map(str::to_owned).collect()
    }

    pub fn sso_authorize_extra_params_vec(&self) -> Vec<(String, String)> {
        url::form_urlencoded::parse(self.sso_authorize_extra_params().as_bytes()).into_owned().collect()
    }
}

use handlebars::{
    Context, DirectorySourceOptions, Handlebars, Helper, HelperResult, Output, RenderContext, RenderErrorReason,
    Renderable,
};

fn load_templates<P>(path: P) -> Handlebars<'static>
where
    P: AsRef<std::path::Path>,
{
    let mut hb = Handlebars::new();
    // Error on missing params
    hb.set_strict_mode(true);
    // Register helpers
    hb.register_helper("case", Box::new(case_helper));
    hb.register_helper("to_json", Box::new(to_json));
    hb.register_helper("webver", Box::new(webver));
    hb.register_helper("vwver", Box::new(vwver));

    macro_rules! reg {
        ($name:expr) => {{
            let template = include_str!(concat!("static/templates/", $name, ".hbs"));
            hb.register_template_string($name, template).unwrap();
        }};
        ($name:expr, $ext:expr) => {{
            reg!($name);
            reg!(concat!($name, $ext));
        }};
        (@withfallback $name:expr) => {{
            let template = include_str!(concat!("static/templates/", $name, ".hbs"));
            hb.register_template_string($name, template).unwrap();
            hb.register_template_string(concat!("fallback_", $name), template).unwrap();
        }};
    }

    // First register default templates here
    reg!("email/email_header");
    reg!("email/email_footer");
    reg!("email/email_footer_text");

    reg!("email/admin_reset_password", ".html");
    reg!("email/change_email_existing", ".html");
    reg!("email/change_email_invited", ".html");
    reg!("email/change_email", ".html");
    reg!("email/delete_account", ".html");
    reg!("email/emergency_access_invite_accepted", ".html");
    reg!("email/emergency_access_invite_confirmed", ".html");
    reg!("email/emergency_access_recovery_approved", ".html");
    reg!("email/emergency_access_recovery_initiated", ".html");
    reg!("email/emergency_access_recovery_rejected", ".html");
    reg!("email/emergency_access_recovery_reminder", ".html");
    reg!("email/emergency_access_recovery_timed_out", ".html");
    reg!("email/incomplete_2fa_login", ".html");
    reg!("email/invite_accepted", ".html");
    reg!("email/invite_confirmed", ".html");
    reg!("email/new_device_logged_in", ".html");
    reg!("email/protected_action", ".html");
    reg!("email/pw_hint_none", ".html");
    reg!("email/pw_hint_some", ".html");
    reg!("email/register_verify_email", ".html");
    reg!("email/send_2fa_removed_from_org", ".html");
    reg!("email/send_emergency_access_invite", ".html");
    reg!("email/send_org_invite", ".html");
    reg!("email/send_single_org_removed_from_org", ".html");
    reg!("email/smtp_test", ".html");
    reg!("email/sso_change_email", ".html");
    reg!("email/twofactor_email", ".html");
    reg!("email/verify_email", ".html");
    reg!("email/welcome_must_verify", ".html");
    reg!("email/welcome", ".html");

    reg!("admin/base");
    reg!("admin/login");
    reg!("admin/settings");
    reg!("admin/users");
    reg!("admin/organizations");
    reg!("admin/diagnostics");

    reg!("404");

    reg!(@withfallback "scss/vaultwarden.scss");
    reg!("scss/user.vaultwarden.scss");

    // And then load user templates to overwrite the defaults
    // Use .hbs extension for the files
    // Templates get registered with their relative name
    hb.register_templates_directory(path, DirectorySourceOptions::default()).unwrap();

    hb
}

fn case_helper<'reg, 'rc>(
    h: &Helper<'rc>,
    r: &'reg Handlebars<'_>,
    ctx: &'rc Context,
    rc: &mut RenderContext<'reg, 'rc>,
    out: &mut dyn Output,
) -> HelperResult {
    let param =
        h.param(0).ok_or_else(|| RenderErrorReason::Other(String::from("Param not found for helper \"case\"")))?;
    let value = param.value().clone();

    if h.params().iter().skip(1).any(|x| x.value() == &value) {
        h.template().map_or(Ok(()), |t| t.render(r, ctx, rc, out))
    } else {
        Ok(())
    }
}

fn to_json<'reg, 'rc>(
    h: &Helper<'rc>,
    _r: &'reg Handlebars<'_>,
    _ctx: &'rc Context,
    _rc: &mut RenderContext<'reg, 'rc>,
    out: &mut dyn Output,
) -> HelperResult {
    let param = h
        .param(0)
        .ok_or_else(|| RenderErrorReason::Other(String::from("Expected 1 parameter for \"to_json\"")))?
        .value();
    let json = serde_json::to_string(param)
        .map_err(|e| RenderErrorReason::Other(format!("Can't serialize parameter to JSON: {e}")))?;
    out.write(&json)?;
    Ok(())
}

// Configure the web-vault version as an integer so it can be used as a comparison smaller or greater then.
// The default is based upon the version since this feature is added.
static WEB_VAULT_VERSION: LazyLock<semver::Version> = LazyLock::new(|| {
    let vault_version = get_active_web_release();
    // Use a single regex capture to extract version components
    let re = regex::Regex::new(r"(\d{4})\.(\d{1,2})\.(\d{1,2})").unwrap();
    re.captures(&vault_version)
        .and_then(|c| {
            (c.len() == 4).then(|| {
                format!("{}.{}.{}", c.get(1).unwrap().as_str(), c.get(2).unwrap().as_str(), c.get(3).unwrap().as_str())
            })
        })
        .and_then(|v| semver::Version::parse(&v).ok())
        .unwrap_or_else(|| semver::Version::parse("2024.6.2").unwrap())
});

// Configure the Vaultwarden version as an integer so it can be used as a comparison smaller or greater then.
// The default is based upon the version since this feature is added.
static VW_VERSION: LazyLock<semver::Version> = LazyLock::new(|| {
    let vw_version = crate::VERSION.unwrap_or("1.32.5");
    // Use a single regex capture to extract version components
    let re = regex::Regex::new(r"(\d{1})\.(\d{1,2})\.(\d{1,2})").unwrap();
    re.captures(vw_version)
        .and_then(|c| {
            (c.len() == 4).then(|| {
                format!("{}.{}.{}", c.get(1).unwrap().as_str(), c.get(2).unwrap().as_str(), c.get(3).unwrap().as_str())
            })
        })
        .and_then(|v| semver::Version::parse(&v).ok())
        .unwrap_or_else(|| semver::Version::parse("1.32.5").unwrap())
});

handlebars::handlebars_helper!(webver: | web_vault_version: String |
    semver::VersionReq::parse(&web_vault_version).expect("Invalid web-vault version compare string").matches(&WEB_VAULT_VERSION)
);
handlebars::handlebars_helper!(vwver: | vw_version: String |
    semver::VersionReq::parse(&vw_version).expect("Invalid Vaultwarden version compare string").matches(&VW_VERSION)
);
