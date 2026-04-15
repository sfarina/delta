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
    pub max_depth: usize,
}

pub struct HunkHeaderScopeResolver {
    provider: Box<dyn ScopeProvider>,
    max_depth: usize,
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
            max_depth: config.hunk_header_scope_config.max_depth,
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
        self.provider
            .resolve(&path, line_number)
            .map(|scope_path| scope_path.render(self.max_depth))
    }

    #[cfg(test)]
    pub fn for_testing(provider: Box<dyn ScopeProvider>) -> Self {
        Self {
            provider,
            max_depth: 2,
        }
    }
}

pub trait ScopeProvider {
    fn resolve(&mut self, path: &Path, line_number: usize) -> Option<ScopePath>;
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
    fn resolve(&mut self, path: &Path, line_number: usize) -> Option<ScopePath> {
        self.providers
            .iter_mut()
            .filter_map(|provider| provider.resolve(path, line_number))
            .max_by_key(|scope_path| scope_path.components.len())
    }
}

struct CtagsLspScopeProvider {
    command: String,
    client: Option<LspClient>,
    disabled: bool,
    workspace_root: Option<PathBuf>,
    symbols_by_path: HashMap<PathBuf, Option<Vec<ScopePathRange>>>,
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

    fn fetch_symbols(&mut self, path: &Path) -> Option<Vec<ScopePathRange>> {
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
    fn resolve(&mut self, path: &Path, line_number: usize) -> Option<ScopePath> {
        let target_line = line_number.saturating_sub(1);
        let symbols = self.fetch_symbols(path)?;
        find_innermost_scope_path(&symbols, target_line)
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
    fn resolve(&mut self, path: &Path, line_number: usize) -> Option<ScopePath> {
        let tags = self.fetch_tags(path)?;
        let target_line = line_number;
        tags.iter()
            .filter(|tag| tag.line <= target_line)
            .filter(|tag| ctags_tag_is_scope_candidate(tag))
            .max_by_key(|tag| tag.line)
            .map(|tag| scope_path_for_ctags_tag(tag, path))
    }
}

struct YamlScopeProvider;

impl ScopeProvider for YamlScopeProvider {
    fn resolve(&mut self, path: &Path, line_number: usize) -> Option<ScopePath> {
        if !matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("yaml" | "yml")
        ) {
            return None;
        }
        let contents = std::fs::read_to_string(path).ok()?;
        resolve_yaml_scope(&contents, line_number).map(|components| ScopePath {
            components,
            separator: ScopeSeparator::Dot,
        })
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

    fn document_symbols(&mut self, path: &Path) -> Option<Vec<ScopePathRange>> {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopePath {
    components: Vec<String>,
    separator: ScopeSeparator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScopeSeparator {
    Dot,
    Markdown,
}

impl ScopePath {
    #[cfg(test)]
    pub fn dot(components: Vec<String>) -> Self {
        Self {
            components,
            separator: ScopeSeparator::Dot,
        }
    }

    fn render(&self, max_depth: usize) -> String {
        let components = if max_depth == 0 || self.components.len() <= max_depth {
            &self.components
        } else {
            &self.components[self.components.len() - max_depth..]
        };
        let separator = match self.separator {
            ScopeSeparator::Dot => ".",
            ScopeSeparator::Markdown => " > ",
        };
        format!(" {}", components.join(separator))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ScopePathRange {
    path: ScopePath,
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

fn parse_document_symbols_result(result: &Value) -> Option<Vec<ScopePathRange>> {
    let symbols = result.as_array()?;
    let first_symbol = symbols.first()?;

    if first_symbol.get("range").is_some() {
        let document_symbols: Vec<DocumentSymbol> = serde_json::from_value(result.clone()).ok()?;
        Some(flatten_document_symbols(&document_symbols, &[]))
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
                .map(|(index, symbol)| ScopePathRange {
                    path: ScopePath {
                        components: symbol_information_components(symbol),
                        separator: ScopeSeparator::Dot,
                    },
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
                })
                .collect(),
        )
    } else {
        None
    }
}

fn find_innermost_scope_path(symbols: &[ScopePathRange], line: usize) -> Option<ScopePath> {
    symbols
        .iter()
        .filter(|symbol| symbol_contains_line(&symbol.range, line))
        .max_by_key(|symbol| (symbol.path.components.len(), symbol.range.start.line))
        .map(|symbol| symbol.path.clone())
}

fn flatten_document_symbols(
    symbols: &[DocumentSymbol],
    parent_components: &[String],
) -> Vec<ScopePathRange> {
    let mut flattened = Vec::new();
    for symbol in symbols {
        let mut components = parent_components.to_vec();
        components.push(symbol.name.clone());
        flattened.push(ScopePathRange {
            path: ScopePath {
                components: components.clone(),
                separator: ScopeSeparator::Dot,
            },
            range: symbol.range.clone(),
        });
        flattened.extend(flatten_document_symbols(&symbol.children, &components));
    }
    flattened
}

fn symbol_information_components(symbol: &SymbolInformation) -> Vec<String> {
    let mut components = symbol
        .container_name
        .as_deref()
        .filter(|container_name| !container_name_looks_like_filename(container_name))
        .map(split_scope_components)
        .unwrap_or_default();
    components.push(symbol.name.clone());
    components
}

fn container_name_looks_like_filename(container_name: &str) -> bool {
    container_name.contains('/')
        || container_name.contains('\\')
        || container_name
            .rsplit_once('.')
            .is_some_and(|(_, extension)| !extension.is_empty() && extension.len() <= 5)
}

fn symbol_contains_line(range: &Range, line: usize) -> bool {
    range.start.line <= line && line <= range.end.line
}

fn scope_path_for_ctags_tag(tag: &CtagsTag, path: &Path) -> ScopePath {
    let separator = scope_separator_for_path(path);
    let mut components = tag
        .scope
        .as_deref()
        .map(split_scope_components)
        .unwrap_or_else(|| match separator {
            ScopeSeparator::Dot => split_scope_components(&tag.name),
            ScopeSeparator::Markdown => vec![tag.name.clone()],
        });
    if components.last().map_or(true, |last| last != &tag.name) && tag.scope.is_some() {
        components.push(tag.name.clone());
    }
    ScopePath {
        components,
        separator,
    }
}

fn split_scope_components(scope: &str) -> Vec<String> {
    scope
        .split(['.', ':'])
        .filter(|part| !part.is_empty())
        .map(|part| part.trim_matches(':').to_string())
        .collect()
}

fn scope_separator_for_path(path: &Path) -> ScopeSeparator {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("md" | "markdown") => ScopeSeparator::Markdown,
        _ => ScopeSeparator::Dot,
    }
}

fn ctags_language_for_path(path: &Path) -> Option<&'static str> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("rs") => Some("Rust"),
        Some("py") => Some("Python"),
        Some("lua") => Some("Lua"),
        Some("c" | "h") => Some("C"),
        Some("cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx") => Some("C++"),
        Some("md" | "markdown") => Some("Markdown"),
        Some("toml") => Some("TOML"),
        _ => None,
    }
}

fn ctags_tag_is_scope_candidate(tag: &CtagsTag) -> bool {
    matches!(
        tag.kind.as_str(),
        "table"
            | "chapter"
            | "section"
            | "subsection"
            | "subsubsection"
            | "l4subsection"
            | "l5subsection"
            | "struct"
            | "class"
            | "implementation"
            | "method"
            | "member"
            | "function"
    )
}

fn resolve_yaml_scope(contents: &str, line_number: usize) -> Option<Vec<String>> {
    let mut stack: Vec<(usize, String)> = Vec::new();
    for (index, line) in contents.lines().enumerate() {
        let current_line = index + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.chars().take_while(|c| *c == ' ').count();
        while stack
            .last()
            .is_some_and(|(stack_indent, _)| *stack_indent >= indent)
        {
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
        Some(stack.into_iter().map(|(_, key)| key).collect::<Vec<_>>())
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
        fn resolve(&mut self, path: &Path, line_number: usize) -> Option<ScopePath> {
            self.scopes
                .get(&(path.to_path_buf(), line_number))
                .cloned()
                .flatten()
                .map(|scope| ScopePath {
                    components: split_scope_components(scope.trim()),
                    separator: ScopeSeparator::Dot,
                })
        }
    }

    #[test]
    fn test_find_innermost_symbol_name_prefers_nested_symbol() {
        let symbols = flatten_document_symbols(
            &[DocumentSymbol {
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
            }],
            &[],
        );

        assert_eq!(
            find_innermost_scope_path(&symbols, 9).map(|scope| scope.render(2)),
            Some(" Outer.inner".into())
        );
        assert_eq!(
            find_innermost_scope_path(&symbols, 3).map(|scope| scope.render(2)),
            Some(" Outer".into())
        );
        assert_eq!(find_innermost_scope_path(&symbols, 99), None);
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
            find_innermost_scope_path(&symbols, 5).map(|scope| scope.render(2)),
            Some(" main".into())
        );
        assert_eq!(
            find_innermost_scope_path(&symbols, 1).map(|scope| scope.render(2)),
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

        assert_eq!(
            provider.resolve(&path, 4).map(|scope| scope.render(2)),
            Some(" Title > Section".into())
        );
        assert_eq!(
            provider.resolve(&path, 1).map(|scope| scope.render(2)),
            Some(" Title".into())
        );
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

        assert_eq!(
            provider.resolve(&path, 5).map(|scope| scope.render(2)),
            Some(" delta.nested".into())
        );
        assert_eq!(
            provider.resolve(&path, 2).map(|scope| scope.render(2)),
            Some(" tool.delta".into())
        );
    }

    #[test]
    fn test_yaml_scope_resolution_uses_nested_key_path() {
        let yaml = "root:\n  child:\n    answer: 41\n";

        assert_eq!(
            resolve_yaml_scope(yaml, 3),
            Some(vec!["root".into(), "child".into(), "answer".into()])
        );
        assert_eq!(
            resolve_yaml_scope(yaml, 2),
            Some(vec!["root".into(), "child".into()])
        );
        assert_eq!(resolve_yaml_scope(yaml, 1), Some(vec!["root".into()]));
    }

    #[test]
    fn test_direct_ctags_scope_provider_resolves_rust_parent_path() {
        let root = std::env::temp_dir().join(format!("delta-rust-scope-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("mini.rs");
        fs::write(
            &path,
            "struct HunkHeaderScopeResolver;\n\nimpl HunkHeaderScopeResolver {\n    fn from_config() {}\n}\n",
        )
        .unwrap();

        let mut provider = DirectCtagsScopeProvider::new("ctags".into());

        assert_eq!(
            provider.resolve(&path, 4).map(|scope| scope.render(2)),
            Some(" HunkHeaderScopeResolver.from_config".into())
        );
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
