extern crate prost_build;
use heck::{ToSnakeCase, ToUpperCamelCase};
use prost_build::Config;
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env::set_var;
use std::io;
use std::path::{Path, PathBuf};
use std::{env, fs};

struct MessageInfo {
    name: String,
    module: String,
    id: u32,
}

const RETIRED_MARKER: &str = "//@build_automatically_generate_message_id@";

// https://docs.rs/prost-build/latest/prost_build/
fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=pb");
    let profile = env::var("PROFILE").unwrap();
    // release 构建直接使用已提交的 src/*.rs，不重新生成；debug 构建每次都按 pb/*.proto 重新生成。
    if profile == "release" {
        println!("cargo:warning=release profile: skipping protobuf regeneration, using checked-in src/*.rs");
        return Ok(());
    }
    // 需要重新生成时必须找到 protoc；找不到直接失败，避免静默沿用过期的生成代码。
    let protoc = resolve_protoc().unwrap_or_else(|searched| {
        panic!(
            "protoc not found; set PROTOC, run AxmolFighter-Tools/protoc/run_proto_gen.ps1 to download it, or put protoc on PATH. Searched: {}",
            searched
        )
    });
    unsafe {
        set_var("PROTOC", protoc);
    }

    // 需要导出的协议文件列表
    let proto_file_list = [
        "pb/client_game.proto",
        "pb/client_battle.proto",
        "pb/client_town.proto",
        "pb/game_battle.proto",
        "pb/game_types.proto",
        "pb/game_town.proto",
        "pb/gateway_client.proto",
        "pb/gateway_internal.proto",
    ];
    let proto_files = proto_file_list.iter().map(dunce::canonicalize).collect::<io::Result<Vec<_>>>()?;
    let (messages, modules) = collect_messages(&proto_files)?;

    // OUT_DIR 跨构建保留；旧文件不能补足本轮缺失的模块。
    let stage = PathBuf::from(env::var_os("OUT_DIR").expect("missing Cargo OUT_DIR")).join("protocol");
    if stage.try_exists()? {
        fs::remove_dir_all(&stage)?;
    }
    fs::create_dir(&stage)?;
    Config::new()
        .out_dir(&stage)
        .type_attribute(".", "#[cfg_attr(feature = \"serde-serialize\", derive(serde::Serialize, serde::Deserialize))]")
        .compile_protos(&proto_files, &[dunce::canonicalize("pb")?])?;

    let mut outputs = BTreeMap::new();
    for module in modules {
        outputs.insert(format!("{module}.rs"), fs::read(stage.join(format!("pb.{module}.rs")))?);
    }
    outputs.insert("message_map.rs".to_owned(), build_code(&messages).into_bytes());
    publish(Path::new("src"), outputs)
}

// 与 run_proto_gen.ps1 一致的 protoc 版本与平台目录：AxmolFighter-Tools/protoc/bin/<版本>/<平台>/protoc[.exe]。
const PROTOC_VERSION: &str = "21.12";

/// 按 protoc 发布包命名规则给出当前构建主机的平台目录名（win64 / osx-aarch_64 / linux-x86_64 ...）。
fn protoc_platform_key() -> Option<String> {
    let arch = match env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch_64",
        _ => return None,
    };
    match env::consts::OS {
        "windows" if arch == "x86_64" => Some("win64".to_string()),
        "macos" => Some(format!("osx-{arch}")),
        "linux" => Some(format!("linux-{arch}")),
        _ => None,
    }
}

/// 查找顺序与 run_proto_gen.ps1 相同：PROTOC 环境变量 → Tools 目录中的当前平台二进制 → PATH。
/// 找不到时返回已搜索位置的描述。
fn resolve_protoc() -> Result<PathBuf, String> {
    println!("cargo:rerun-if-env-changed=PROTOC");
    if let Some(path) = env::var_os("PROTOC") {
        return Ok(PathBuf::from(path));
    }
    let file_name = if cfg!(windows) { "protoc.exe" } else { "protoc" };
    let mut searched = Vec::new();
    match protoc_platform_key() {
        Some(platform) => {
            let tools_protoc = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../AxmolFighter-Tools/protoc/bin")
                .join(PROTOC_VERSION)
                .join(&platform)
                .join(file_name);
            if tools_protoc.is_file() {
                return Ok(tools_protoc);
            }
            searched.push(tools_protoc.display().to_string());
        }
        None => searched.push(format!("(no bundled protoc for host {}-{})", env::consts::OS, env::consts::ARCH)),
    }
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join(file_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    searched.push(format!("{file_name} on PATH"));
    Err(searched.join(", "))
}

/// Converts a `camelCase` or `SCREAMING_SNAKE_CASE` identifier to a `lower_snake` case Rust field
/// identifier.
fn to_snake(s: &str) -> String {
    let mut ident = s.to_snake_case();

    // Use a raw identifier if the identifier matches a Rust keyword:
    // https://doc.rust-lang.org/reference/keywords.html.
    match ident.as_str() {
        // 2015 strict keywords.
        | "as" | "break" | "const" | "continue" | "else" | "enum" | "false"
        | "fn" | "for" | "if" | "impl" | "in" | "let" | "loop" | "match" | "mod" | "move" | "mut"
        | "pub" | "ref" | "return" | "static" | "struct" | "trait" | "true"
        | "type" | "unsafe" | "use" | "where" | "while"
        // 2018 strict keywords.
        | "dyn"
        // 2015 reserved keywords.
        | "abstract" | "become" | "box" | "do" | "final" | "macro" | "override" | "priv" | "typeof"
        | "unsized" | "virtual" | "yield"
        // 2018 reserved keywords.
        | "async" | "await" | "try" => ident.insert_str(0, "r#"),
        // the following keywords are not supported as raw identifiers and are therefore suffixed with an underscore.
        "self" | "super" | "extern" | "crate" => ident += "_",
        _ => (),
    }
    ident
}

/// Converts a `snake_case` identifier to an `UpperCamel` case Rust type identifier.
fn to_upper_camel(s: &str) -> String {
    let mut ident = s.to_upper_camel_case();

    // Suffix an underscore for the `Self` Rust keyword as it is not allowed as raw identifier.
    if ident == "Self" {
        ident += "_";
    }
    ident
}

fn format_message_full_type(message_info: &MessageInfo) -> String {
    format!("super::{}::{}", message_info.module, to_upper_camel(&message_info.name))
}

fn format_message_type_name(message_info: &MessageInfo) -> String {
    format!("{}{}", to_upper_camel(&message_info.module), to_upper_camel(&message_info.name))
}

fn build_code(messages: &[MessageInfo]) -> String {
    let mut code_message = Vec::new();
    let mut code_from_impl = Vec::new();
    let mut code_get_message_id = Vec::new();
    let mut code_decode_message = Vec::new();
    let mut code_encode_message = Vec::new();
    let mut code_get_message_size = Vec::new();
    let mut code_encode_raw_message = Vec::new();
    let mut code_serialize_to_json = Vec::new();

    messages.iter().for_each(|info| {
        let code = format!("    {}({}),", format_message_type_name(info), format_message_full_type(info));
        code_message.push(code);

        let code = format!(
            r#"impl From<{}> for MessageType {{
    fn from(v: {}) -> Self {{
        MessageType::{}(v)
    }}
}}"#,
            format_message_full_type(info),
            format_message_full_type(info),
            format_message_type_name(info)
        );
        code_from_impl.push(code);

        let code = format!("        MessageType::{}(_) => Some({}u32),", format_message_type_name(info), info.id);
        code_get_message_id.push(code);

        let code = format!(
            r#"        {}u32 => match {}::decode(bytes) {{
            Ok(message) => Ok(MessageType::{}(message)),
            Err(err) => Err(err),
        }},"#,
            info.id,
            format_message_full_type(info),
            format_message_type_name(info)
        );
        code_decode_message.push(code);

        let code = format!(
            r#"        MessageType::{}(msg) => Some(({}u32, msg.encode_to_vec())),"#,
            format_message_type_name(info),
            info.id
        );
        code_encode_message.push(code);

        let code = format!(r#"        MessageType::{}(msg) => msg.encoded_len(),"#, format_message_type_name(info),);
        code_get_message_size.push(code);

        let code = format!(r#"        MessageType::{}(msg) => msg.encode_raw(buf),"#, format_message_type_name(info));
        code_encode_raw_message.push(code);

        let code = format!(r#"        MessageType::{}(msg) => serde_json::to_string(&msg),"#, format_message_type_name(info));
        code_serialize_to_json.push(code);
    });

    let code = format!(
        r#"use bytes::BufMut;
use prost::{{DecodeError, Message}};

#[derive(Clone)]
pub enum MessageType {{
    None,
{}
}}

impl MessageType {{
    pub fn is_none(&self) -> bool {{
        matches!(self, MessageType::None)
    }}
}}

{}

pub fn get_message_id(message: &MessageType) -> Option<u32> {{
    match message {{
{}
        _ => None,
    }}
}}

pub fn decode_message(message_id: u32, bytes: &[u8]) -> Result<MessageType, DecodeError> {{
    match message_id {{
{}
        _ => Err(DecodeError::new("unknown message id")),
    }}
}}

pub fn encode_message(message: &MessageType) -> Option<(u32, Vec<u8>)> {{
    match message {{
{}
        _ => None,
    }}
}}

pub fn get_message_size(message: &MessageType) -> usize {{
    match message {{
{}
        _ => 0,
    }}
}}

pub fn encode_raw_message(message: &MessageType, buf: &mut impl BufMut) {{
    match message {{
{}
        _ => {{}}
    }}
}}

#[cfg(feature = "serde-serialize")]
pub fn serialize_to_json(message: &MessageType) -> serde_json::Result<String> {{
    match message {{
{}
        _ => Ok("null".into()),
    }}
}}
"#,
        code_message.join("\n"),
        code_from_impl.join("\n"),
        code_get_message_id.join("\n"),
        code_decode_message.join("\n"),
        code_encode_message.join("\n"),
        code_get_message_size.join("\n"),
        code_encode_raw_message.join("\n"),
        code_serialize_to_json.join("\n")
    );

    code
}

fn collect_messages(proto_files: &[PathBuf]) -> io::Result<(Vec<MessageInfo>, BTreeSet<String>)> {
    let package_re = Regex::new(r#"^package\s+PB\.(\w+)"#).unwrap();
    let msg_re = Regex::new(r#"^message\s+(\w+)"#).unwrap();
    let id_match_re = Regex::new(r#"^enum\s+MsgId\b"#).unwrap();
    let id_re = Regex::new(r#"\bId\s*=\s*(\d+)\s*;"#).unwrap();

    let mut messages = Vec::new();
    let mut ids = HashSet::new();
    let mut modules = BTreeSet::new();
    for filename in proto_files {
        let mut module = String::new();
        let mut msg_name = String::new();
        let mut in_msg_id_enum = false;
        let mut msg_id = None;

        let contents = fs::read_to_string(filename)?;
        for (index, line) in contents.lines().enumerate() {
            let line = line.trim();
            let invalid = |reason: &str| {
                io::Error::new(io::ErrorKind::InvalidData, format!("{}:{}: {reason}", filename.display(), index + 1))
            };
            if line.starts_with(RETIRED_MARKER) {
                return Err(invalid("retired MsgId marker; declare the enum directly"));
            }
            let line = line.split_once("//").map_or(line, |(code, _)| code);
            if let Some(package) = package_re.captures(line) {
                module = to_snake(&package[1]);
            } else if let Some(message) = msg_re.captures(line) {
                msg_name = message[1].to_owned();
            } else if id_match_re.is_match(line) {
                in_msg_id_enum = true;
            }
            if !in_msg_id_enum {
                continue;
            }
            if let Some(value) = id_re.captures(line) {
                msg_id = Some(value[1].parse::<u32>().map_err(|_| invalid("invalid message ID"))?);
            }
            if line.contains('}') {
                let id = msg_id.take().ok_or_else(|| invalid("missing Id in MsgId enum"))?;
                if !ids.insert(id) {
                    return Err(invalid(&format!("duplicate message ID {id} for {module}::{msg_name}")));
                }
                messages.push(MessageInfo { name: msg_name.clone(), module: module.clone(), id });
                in_msg_id_enum = false;
            }
        }
        if matches!(module.as_str(), "" | "lib" | "message_map") {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("invalid protocol package in {}", filename.display())));
        }
        modules.insert(module);
    }
    Ok((messages, modules))
}

fn publish(src: &Path, outputs: BTreeMap<String, Vec<u8>>) -> io::Result<()> {
    let mut changes = Vec::new();
    for (name, bytes) in outputs {
        let dest = src.join(&name);
        let exists = match fs::read(&dest) {
            Ok(current) if current == bytes => continue,
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        changes.push((dest, bytes, exists));
    }
    if changes.is_empty() {
        return Ok(());
    }

    // OUT_DIR 和源码可能不同卷。先在目标卷备齐全部替换件与回滚件，再逐文件原子替换。
    let pending = src.join(".protocol-publish");
    fs::create_dir(&pending)?;
    let staged = |dest: &Path, extension: &str| pending.join(dest.file_name().unwrap()).with_extension(extension);
    let mut installed = 0;
    let result = (|| -> io::Result<()> {
        for (dest, bytes, exists) in &changes {
            fs::write(staged(dest, "new"), bytes)?;
            if *exists {
                fs::copy(dest, staged(dest, "old"))?;
            }
        }
        for (dest, _, _) in &changes {
            fs::rename(staged(dest, "new"), dest)?;
            installed += 1;
        }
        Ok(())
    })();
    if let Err(error) = &result {
        let mut failures = Vec::new();
        for (dest, _, exists) in changes[..installed].iter().rev() {
            let restore = if *exists { fs::rename(staged(dest, "old"), dest) } else { fs::remove_file(dest) };
            if let Err(e) = restore {
                failures.push(format!("{}: {e}", dest.display()));
            }
        }
        if !failures.is_empty() {
            return Err(io::Error::other(format!(
                "publish failed: {error}; rollback failed for {}; retained {}", failures.join(", "), pending.display()
            )));
        }
    }
    fs::remove_dir_all(pending)?;
    result
}
