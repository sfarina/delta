use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::Config;
use crate::utils::path;

#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
pub struct HunkHeaderScopeConfig {
    pub enabled: bool,
    pub command: String,
}

pub struct HunkHeaderScopeResolver {
    provider: Box<dyn ScopeProvider>,
}

impl HunkHeaderScopeResolver {
    pub fn from_config(config: &Config) -> Option<Self> {
        if !config.hunk_header_scope_config.enabled {
            return None;
        }

        Some(Self {
            provider: Box::new(ChainScopeProvider::new(vec![
                Box::new(CtagsLspScopeProvider::new(
                    config.hunk_header_scope_config.command.clone(),
                )),
                Box::new(DirectCtagsScopeProvider::new("ctags".into())),
                Box::new(YamlScopeProvider),
            ])),
        })
    }

    pub fn resolve(&mut self, path: &str, line_number: usize, config: &Config) -> Option<String> {
        if line_number == 0 {
            return None;
        }
        let path = path::absolute_path(path, config)?;
        if !path.is_file() {
            return None;
        }
        self.provider.resolve(&path, line_number)
    }

    #[cfg(test)]
    pub fn for_testing(provider: Box<dyn ScopeProvider>) -> Self {
        Self { provider }
    }
}

pub trait ScopeProvider {
    fn resolve(&mut self, path: &Path, line_number: usize) -> Option<String>;
}

struct ChainScopeProvider {
    providers: Vec<Box<dyn ScopeProvider>>,
}

impl ChainScopeProvider {
    fn new(providers: Vec<Box<dyn ScopeProvider>>) -> Self {
        Self { providers }
    }
}

impl ScopeProvider for ChainScopeProvider {
    fn resolve(&mut self, path: &Path, line_number: usize) -> Option<String> {
        self.providers
            .iter_mut()
            .find_map(|provider| provider.resolve(path, line_number))
    }
}

struct CtagsLspScopeProvider {
    command: String,
    client: Option<LspClient>,
    disabled: bool,
    workspace_root: Option<PathBuf>,
    symbols_by_path: HashMap<PathBuf, Option<Vec<DocumentSymbol>>>,
}

impl CtagsLspScopeProvider {
    fn new(command: String) -> Self {
        Self {
            command,
            client: None,
            disabled: false,
            workspace_root: None,
            symbols_by_path: HashMap::new(),
        }
    }

    fn client(&mut self, path: &Path) -> Option<&mut LspClient> {
        if self.disabled {
            return None;
        }
        let workspace_root = path.parent()?.to_path_buf();
        if self.workspace_root.as_ref() != Some(&workspace_root) {
            self.client = None;
            self.workspace_root = Some(workspace_root.clone());
            self.symbols_by_path.clear();
        }
        if self.client.is_none() {
            self.client = match LspClient::start(&self.command, &workspace_root) {
                Some(client) => Some(client),
                None => {
                    self.disabled = true;
                    None
                }
            };
        }
        self.client.as_mut()
    }

    fn fetch_symbols(&mut self, path: &Path) -> Option<Vec<DocumentSymbol>> {
        if let Some(cached) = self.symbols_by_path.get(path) {
            return cached.clone();
        }

        let result = match self.client(path) {
            Some(client) => client.document_symbols(path),
            None => None,
        };
        self.symbols_by_path
            .insert(path.to_path_buf(), result.clone());
        result
    }
}

impl ScopeProvider for CtagsLspScopeProvider {
    fn resolve(&mut self, path: &Path, line_number: usize) -> Option<String> {
        let target_line = line_number.saturating_sub(1);
        let symbols = self.fetch_symbols(path)?;
        find_innermost_symbol_name(&symbols, target_line)
    }
}

struct DirectCtagsScopeProvider {
    command: String,
    tags_by_path: HashMap<PathBuf, Option<Vec<CtagsTag>>>,
}

impl DirectCtagsScopeProvider {
    fn new(command: String) -> Self {
        Self {
            command,
            tags_by_path: HashMap::new(),
        }
    }

    fn fetch_tags(&mut self, path: &Path) -> Option<Vec<CtagsTag>> {
        if let Some(cached) = self.tags_by_path.get(path) {
            return cached.clone();
        }

        let result = self.run_ctags(path);
        self.tags_by_path.insert(path.to_path_buf(), result.clone());
        result
    }

    fn run_ctags(&self, path: &Path) -> Option<Vec<CtagsTag>> {
        let language = ctags_language_for_path(path)?;
        let output = Command::new(&self.command)
            .arg("--output-format=json")
            .arg("--fields=+nK")
            .arg("--extras=-F")
            .arg(format!("--languages={language}"))
            .arg(path)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }

        let mut tags = output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .filter_map(|line| serde_json::from_slice::<CtagsTag>(line).ok())
            .collect::<Vec<_>>();
        if tags.is_empty() {
            return None;
        }
        tags.sort_by_key(|tag| tag.line);
        Some(tags)
    }
}

impl ScopeProvider for DirectCtagsScopeProvider {
    fn resolve(&mut self, path: &Path, line_number: usize) -> Option<String> {
        let tags = self.fetch_tags(path)?;
        let target_line = line_number;
        tags.iter()
            .enumerate()
            .filter(|(_, tag)| tag.line <= target_line)
            .map(|(index, tag)| {
                let next_start = tags.get(index + 1).map(|next| next.line).unwrap_or(usize::MAX);
                (tag, next_start)
            })
            .filter(|(tag, next_start)| target_line < *next_start || tag.line == target_line)
            .filter(|(tag, _)| ctags_tag_is_scope_candidate(tag))
            .max_by_key(|(tag, _)| tag.line)
            .map(|(tag, _)| format!(" {}", render_ctags_tag_name(tag)))
    }
}

struct YamlScopeProvider;

impl ScopeProvider for YamlScopeProvider {
    fn resolve(&mut self, path: &Path, line_number: usize) -> Option<String> {
        if !matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("yaml" | "yml")
        ) {
            return None;
        }
        let contents = std::fs::read_to_string(path).ok()?;
        resolve_yaml_scope(&contents, line_number).map(|scope| format!(" {}", scope))
    }
}

struct LspClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl LspClient {
    fn start(command: &str, workspace_root: &Path) -> Option<Self> {
        let mut command_parts = shell_words::split(command)
            .ok()
            .filter(|parts| !parts.is_empty());
        let mut process = if let Some(parts) = command_parts.take() {
            let mut process = Command::new(&parts[0]);
            process.args(&parts[1..]);
            process
        } else {
            Command::new(command)
        };
        let mut child = process
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let mut client = Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        };

        client.initialize(workspace_root)?;
        Some(client)
    }

    fn initialize(&mut self, workspace_root: &Path) -> Option<()> {
        let id = self.next_request_id();
        let root_uri = path_to_file_uri(workspace_root)?;
        self.write_message(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "processId": serde_json::Value::Null,
                "clientInfo": {
                    "name": "delta",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "rootUri": root_uri,
                "workspaceFolders": [{
                    "uri": root_uri,
                    "name": workspace_root.file_name().and_then(|name| name.to_str()).unwrap_or("delta"),
                }],
                "capabilities": {}
            }
        }))?;
        let _ = self.read_response(id)?;
        self.write_notification("initialized", json!({}))?;
        Some(())
    }

    fn document_symbols(&mut self, path: &Path) -> Option<Vec<DocumentSymbol>> {
        let id = self.next_request_id();
        self.write_message(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "textDocument/documentSymbol",
            "params": {
                "textDocument": {
                    "uri": path_to_file_uri(path)?,
                }
            }
        }))?;
        let response = self.read_response(id)?;
        let result = response.get("result")?;
        if result.is_null() {
            return None;
        }
        parse_document_symbols_result(result)
    }

    fn next_request_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn write_notification(&mut self, method: &str, params: Value) -> Option<()> {
        self.write_message(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    fn write_message(&mut self, message: &Value) -> Option<()> {
        let body = serde_json::to_vec(message).ok()?;
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).ok()?;
        self.stdin.write_all(&body).ok()?;
        self.stdin.flush().ok()?;
        Some(())
    }

    fn read_response(&mut self, expected_id: u64) -> Option<Value> {
        loop {
            let message = self.read_message()?;
            match message.get("id").and_then(|id| id.as_u64()) {
                Some(id) if id == expected_id => return Some(message),
                _ => continue,
            }
        }
    }

    fn read_message(&mut self) -> Option<Value> {
        let mut content_length = None;
        let mut line = String::new();
        loop {
            line.clear();
            self.stdout.read_line(&mut line).ok()?;
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("Content-Length") {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
        let content_length = content_length?;
        let mut body = vec![0; content_length];
        self.stdout.read_exact(&mut body).ok()?;
        serde_json::from_slice(&body).ok()
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct DocumentSymbol {
    name: String,
    #[serde(default)]
    detail: Option<String>,
    range: Range,
    #[serde(default)]
    children: Vec<DocumentSymbol>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Range {
    start: Position,
    end: Position,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Position {
    line: usize,
    character: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct SymbolInformation {
    name: String,
    #[serde(default, rename = "containerName")]
    container_name: Option<String>,
    location: SymbolLocation,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct SymbolLocation {
    range: Range,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct CtagsTag {
    name: String,
    line: usize,
    kind: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default, rename = "scopeKind")]
    scope_kind: Option<String>,
}

fn parse_document_symbols_result(result: &Value) -> Option<Vec<DocumentSymbol>> {
    let symbols = result.as_array()?;
    let first_symbol = symbols.first()?;

    if first_symbol.get("range").is_some() {
        serde_json::from_value(result.clone()).ok()
    } else if first_symbol.get("location").is_some() {
        let mut symbol_information: Vec<SymbolInformation> =
            serde_json::from_value(result.clone()).ok()?;
        symbol_information.sort_by_key(|symbol| {
            (
                symbol.location.range.start.line,
                symbol.location.range.start.character,
            )
        });
        Some(
            symbol_information
                .iter()
                .enumerate()
                .map(|(index, symbol)| DocumentSymbol {
                    name: symbol.name.clone(),
                    detail: None,
                    range: Range {
                        start: symbol.location.range.start.clone(),
                        end: Position {
                            line: symbol_information
                                .get(index + 1)
                                .map(|next| next.location.range.start.line.saturating_sub(1))
                                .unwrap_or(usize::MAX),
                            character: usize::MAX,
                        },
                    },
                    children: vec![],
                })
                .collect(),
        )
    } else {
        None
    }
}

fn find_innermost_symbol_name(symbols: &[DocumentSymbol], line: usize) -> Option<String> {
    symbols
        .iter()
        .find_map(|symbol| find_in_symbol(symbol, line))
        .map(render_symbol_name)
}

fn find_in_symbol<'a>(symbol: &'a DocumentSymbol, line: usize) -> Option<&'a DocumentSymbol> {
    if !symbol_contains_line(symbol, line) {
        return None;
    }
    symbol
        .children
        .iter()
        .find_map(|child| find_in_symbol(child, line))
        .or(Some(symbol))
}

fn symbol_contains_line(symbol: &DocumentSymbol, line: usize) -> bool {
    symbol.range.start.line <= line && line <= symbol.range.end.line
}

fn render_symbol_name(symbol: &DocumentSymbol) -> String {
    match symbol.detail.as_deref() {
        Some(detail) if !detail.trim().is_empty() => format!(" {} {}", symbol.name, detail),
        _ => format!(" {}", symbol.name),
    }
}

fn ctags_language_for_path(path: &Path) -> Option<&'static str> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("md" | "markdown") => Some("Markdown"),
        Some("toml") => Some("TOML"),
        _ => None,
    }
}

fn ctags_tag_is_scope_candidate(tag: &CtagsTag) -> bool {
    matches!(
        tag.kind.as_str(),
        "table" | "chapter" | "section" | "subsection" | "subsubsection" | "l4subsection"
            | "l5subsection"
    )
}

fn render_ctags_tag_name(tag: &CtagsTag) -> String {
    tag.name.clone()
}

fn resolve_yaml_scope(contents: &str, line_number: usize) -> Option<String> {
    let mut stack: Vec<(usize, String)> = Vec::new();
    for (index, line) in contents.lines().enumerate() {
        let current_line = index + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.chars().take_while(|c| *c == ' ').count();
        while stack.last().is_some_and(|(stack_indent, _)| *stack_indent >= indent) {
            stack.pop();
        }

        if let Some(key) = parse_yaml_key(trimmed) {
            stack.push((indent, key));
        }

        if current_line >= line_number {
            break;
        }
    }
    if stack.is_empty() {
        None
    } else {
        Some(
            stack.into_iter()
                .map(|(_, key)| key)
                .collect::<Vec<_>>()
                .join("."),
        )
    }
}

fn parse_yaml_key(trimmed: &str) -> Option<String> {
    let trimmed = trimmed.strip_prefix("- ").unwrap_or(trimmed);
    let (key, _) = trimmed.split_once(':')?;
    let key = key.trim();
    if key.is_empty() {
        None
    } else {
        Some(key.to_string())
    }
}

fn path_to_file_uri(path: &Path) -> Option<String> {
    let path = path.canonicalize().ok()?;
    #[cfg(windows)]
    let uri_path = format!(
        "/{}",
        percent_encode_file_uri_path(&path.to_string_lossy().replace('\\', "/"))
    );
    #[cfg(not(windows))]
    let uri_path = percent_encode_file_uri_path(&path.to_string_lossy());

    Some(format!("file://{uri_path}"))
}

fn percent_encode_file_uri_path(path: &str) -> String {
    let mut encoded = String::new();
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct StaticScopeProvider {
        scopes: HashMap<(PathBuf, usize), Option<String>>,
    }

    impl ScopeProvider for StaticScopeProvider {
        fn resolve(&mut self, path: &Path, line_number: usize) -> Option<String> {
            self.scopes
                .get(&(path.to_path_buf(), line_number))
                .cloned()
                .flatten()
        }
    }

    #[test]
    fn test_find_innermost_symbol_name_prefers_nested_symbol() {
        let symbols = vec![DocumentSymbol {
            name: "Outer".into(),
            detail: None,
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 20,
                    character: 0,
                },
            },
            children: vec![DocumentSymbol {
                name: "inner".into(),
                detail: Some("(arg: i32)".into()),
                range: Range {
                    start: Position {
                        line: 8,
                        character: 0,
                    },
                    end: Position {
                        line: 12,
                        character: 0,
                    },
                },
                children: vec![],
            }],
        }];

        assert_eq!(
            find_innermost_symbol_name(&symbols, 9),
            Some(" inner (arg: i32)".into())
        );
        assert_eq!(
            find_innermost_symbol_name(&symbols, 3),
            Some(" Outer".into())
        );
        assert_eq!(find_innermost_symbol_name(&symbols, 99), None);
    }

    #[test]
    fn test_parse_document_symbols_result_accepts_symbol_information() {
        let result = serde_json::json!([
            {
                "name": "helper",
                "containerName": "mini.c",
                "location": {
                    "range": {
                        "start": { "line": 0, "character": 4 },
                        "end": { "line": 0, "character": 10 }
                    }
                }
            },
            {
                "name": "main",
                "containerName": "mini.c",
                "location": {
                    "range": {
                        "start": { "line": 4, "character": 4 },
                        "end": { "line": 4, "character": 8 }
                    }
                }
            }
        ]);

        let symbols = parse_document_symbols_result(&result).unwrap();

        assert_eq!(
            find_innermost_symbol_name(&symbols, 5),
            Some(" main".into())
        );
        assert_eq!(
            find_innermost_symbol_name(&symbols, 1),
            Some(" helper".into())
        );
    }

    #[test]
    fn test_direct_ctags_scope_provider_resolves_markdown_sections() {
        let root = std::env::temp_dir().join(format!("delta-md-scope-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("mini.md");
        fs::write(&path, "# Title\n\n## Section\n\nSome text.\n").unwrap();

        let mut provider = DirectCtagsScopeProvider::new("ctags".into());

        assert_eq!(provider.resolve(&path, 4), Some(" Section".into()));
        assert_eq!(provider.resolve(&path, 1), Some(" Title".into()));
    }

    #[test]
    fn test_direct_ctags_scope_provider_resolves_toml_tables() {
        let root = std::env::temp_dir().join(format!("delta-toml-scope-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("mini.toml");
        fs::write(
            &path,
            "[tool.delta]\nmode = \"test\"\n\n[tool.delta.nested]\nanswer = 41\n",
        )
        .unwrap();

        let mut provider = DirectCtagsScopeProvider::new("ctags".into());

        assert_eq!(provider.resolve(&path, 5), Some(" tool.delta.nested".into()));
        assert_eq!(provider.resolve(&path, 2), Some(" tool.delta".into()));
    }

    #[test]
    fn test_yaml_scope_resolution_uses_nested_key_path() {
        let yaml = "root:\n  child:\n    answer: 41\n";

        assert_eq!(resolve_yaml_scope(yaml, 3), Some("root.child.answer".into()));
        assert_eq!(resolve_yaml_scope(yaml, 2), Some("root.child".into()));
        assert_eq!(resolve_yaml_scope(yaml, 1), Some("root".into()));
    }

    #[test]
    fn test_percent_encode_file_uri_path() {
        assert_eq!(
            percent_encode_file_uri_path("/tmp/with spaces.rs"),
            "/tmp/with%20spaces.rs"
        );
    }

    #[test]
    fn test_resolver_uses_absolute_path() {
        let config = crate::tests::integration_test_utils::make_config_from_args(&[
            "--hunk-header-scope-aware",
        ]);
        let path = std::env::current_dir().unwrap().join("Cargo.toml");
        let mut scopes = HashMap::new();
        scopes.insert((path.clone(), 1), Some(" Cargo".into()));
        let mut resolver =
            HunkHeaderScopeResolver::for_testing(Box::new(StaticScopeProvider { scopes }));

        assert_eq!(
            resolver.resolve(path.to_string_lossy().as_ref(), 1, &config),
            Some(" Cargo".into())
        );
    }
}
