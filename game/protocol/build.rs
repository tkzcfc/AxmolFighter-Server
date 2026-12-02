extern crate prost_build;
use heck::{ToSnakeCase, ToUpperCamelCase};
use prost_build::Config;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::env::set_var;
use std::io;
use std::path::{Path, PathBuf};
use std::{env, fs};

#[derive(Debug)]
struct MessageInfo {
    name: String,
    package: String,
    id: u32,
}

const ANNOTATION_PREFIX: &str = "//@build_automatically_generate_message_id@";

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
    let include_list = [dunce::canonicalize("pb").unwrap()];
    let out_dir = Path::new("src");

    // 使用迭代器功能将proto_file_list里面的路径转换为绝对路径
    let proto_file_list: Vec<_> = proto_file_list
        .iter()
        .map(|p| env::current_dir().unwrap().join(p))
        .map(|p| dunce::canonicalize(p).unwrap())
        .collect();

    let mut backups = HashMap::new();

    // 备份协议文件
    for proto_file in &proto_file_list {
        let contents = fs::read_to_string(proto_file)?;
        let proto_file = env::current_dir()?.join(proto_file);
        backups.insert(proto_file, contents);
    }

    let result = build(&proto_file_list, &include_list, out_dir);

    // 还原协议文件
    for proto_file in &proto_file_list {
        let proto_file = env::current_dir()?.join(proto_file);
        let content = backups.get(&proto_file).unwrap();

        let lines = content
            .lines()
            .map(|line| {
                if line.starts_with(ANNOTATION_PREFIX) {
                    return line.trim_start_matches(ANNOTATION_PREFIX);
                }
                line
            })
            .collect::<Vec<&str>>();

        fs::write(&proto_file, lines.join("\n"))?;
    }

    match result {
        Ok(messages) => {
            // 检查消息id是否重复
            let mut set = HashSet::new();
            for it in messages.iter() {
                if !set.insert(it.id) {
                    panic!("消息id重复：{:?}", it);
                }
            }
        }
        Err(err) => {
            return Err(err);
        }
    }

    Ok(())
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

fn format_package_name(message_info: &MessageInfo) -> String {
    let package = message_info.package.replace("PB.", "");
    to_snake(&package)
}

fn format_message_full_type(message_info: &MessageInfo) -> String {
    format!("super::{}::{}", format_package_name(message_info), to_upper_camel(&message_info.name))
}

fn format_message_type_name(message_info: &MessageInfo) -> String {
    format!("{}{}", to_upper_camel(&format_package_name(message_info)), to_upper_camel(&message_info.name))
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

fn build(proto_file_list: &[impl AsRef<Path>], include_list: &[impl AsRef<Path>], out_dir: &Path) -> io::Result<Vec<MessageInfo>> {
    let package_re = Regex::new(r#"package\s+([\w.]+)"#).unwrap();
    let msg_re = Regex::new(r#"message\s+(\w+)"#).unwrap();
    let id_match_re = Regex::new(r#"enum\s+MsgId\s+"#).unwrap();
    let id_re = Regex::new(r#"Id\s+=\s+(\d+);"#).unwrap();

    let mut messages = Vec::new();

    // 备份并修改协议文件
    for filename in proto_file_list {
        // 当前包名
        let mut package_name = String::new();
        // 当前消息名称
        let mut msg_name = String::new();
        // 当前消息id
        let mut msg_id = 0u32;
        let mut in_msg_id_enum = false;
        let mut msg_id_recorded = false;

        let mut lines = Vec::new();

        let contents = fs::read_to_string(filename)?;

        for line in contents.lines() {
            lines.push(line.to_string());

            let line = line.trim();

            // 获取包名
            if line.starts_with("package") {
                for id_cap in package_re.captures_iter(line) {
                    package_name = id_cap.get(1).map_or("", |m| m.as_str()).to_string();
                }
            } else if line.starts_with("message ") {
                for msg_cap in msg_re.captures_iter(line) {
                    msg_name = msg_cap.get(1).map_or("", |m| m.as_str()).to_string();
                }
            } else if line.starts_with("enum") && id_match_re.captures(line).is_some() {
                in_msg_id_enum = true;
                msg_id_recorded = false;
                for id_cap in id_re.captures_iter(line) {
                    msg_id = id_cap.get(1).map_or("", |m| m.as_str()).parse().expect("message id not a number");
                    messages.push(MessageInfo {
                        name: msg_name.clone(),
                        package: package_name.clone(),
                        id: msg_id,
                    });
                    msg_id_recorded = true;
                }
                if line.contains('}') {
                    in_msg_id_enum = false;
                }
            } else if in_msg_id_enum {
                for id_cap in id_re.captures_iter(line) {
                    if !msg_id_recorded {
                        msg_id = id_cap.get(1).map_or("", |m| m.as_str()).parse().expect("message id not a number");
                        messages.push(MessageInfo {
                            name: msg_name.clone(),
                            package: package_name.clone(),
                            id: msg_id,
                        });
                        msg_id_recorded = true;
                    }
                }
                if line.contains('}') {
                    in_msg_id_enum = false;
                }
            } else if (line.starts_with(ANNOTATION_PREFIX) || line.starts_with("enum")) && id_match_re.captures(line).is_some() {
                let mut has_id = false;
                for id_cap in id_re.captures_iter(line) {
                    has_id = true;
                    msg_id = id_cap.get(1).map_or("", |m| m.as_str()).parse().expect("message id not a number");
                }
                if has_id {
                    // 注释消息id
                    if !line.starts_with(ANNOTATION_PREFIX) {
                        *lines.last_mut().unwrap() = format!("{}{}", ANNOTATION_PREFIX, lines.last().unwrap());
                    }
                    messages.push(MessageInfo {
                        name: msg_name.clone(),
                        package: package_name.clone(),
                        id: msg_id,
                    });
                }
            }
        }

        fs::write(filename, lines.join("\n"))?;
    }

    fs::write(out_dir.join("message_map.rs"), build_code(&messages))?;

    Config::new()
        .out_dir(out_dir)
        .type_attribute(".", "#[cfg_attr(feature = \"serde-serialize\", derive(serde::Serialize, serde::Deserialize))]")
        .compile_protos(proto_file_list, include_list)?;

    // 将生成的 pb.abc_def.rc重命名为abc_def.rc
    for entry in fs::read_dir(out_dir)? {
        let entry = entry?;
        let path = entry.path();

        // 判断文件是否以pb.开头
        if let Some(name) = path.file_stem()
            && name.to_string_lossy().starts_with("pb.")
        {
            let new_name = name.to_string_lossy().replace("pb.", "");
            let new_path = out_dir.join(new_name + ".rs");
            // 重命名文件
            fs::rename(path, new_path)?;
        }
    }

    Ok(messages)
}
