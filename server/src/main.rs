use std::{
    collections::HashMap,
    fs,
    io::{self, BufRead, BufReader, Write},
    ops::Range as ByteRange,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use anyhow::{Context as _, Result, bail};
use lsp_types::{
    DidChangeTextDocumentParams, DidChangeWatchedFilesParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, GotoDefinitionParams, Location, Position,
    Range, ReferenceParams, Uri,
};
use regex::Regex;
use serde_json::{Value, json};
use walkdir::{DirEntry, WalkDir};

const MAX_SOURCE_FILE_SIZE: u64 = 2 * 1024 * 1024;

fn main() -> Result<()> {
    Server::default().run()
}

#[derive(Default)]
struct Server {
    documents: HashMap<Uri, Document>,
    root_path: Option<PathBuf>,
}

impl Server {
    fn run(mut self) -> Result<()> {
        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        let stdout = io::stdout();
        let mut writer = stdout.lock();

        while let Some(message) = read_message(&mut reader)? {
            let method = message
                .get("method")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let Some(method) = method else {
                continue;
            };

            let id = message.get("id").cloned();
            let parameters = message.get("params").cloned().unwrap_or(Value::Null);
            let result = self.handle(&method, parameters);

            if let Some(id) = id {
                match result {
                    Ok(result) => write_message(
                        &mut writer,
                        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    )?,
                    Err(error) => write_message(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32603, "message": error.to_string()},
                        }),
                    )?,
                }
            } else if let Err(error) = result {
                eprintln!("failed to handle {method}: {error:#}");
            }

            if method == "exit" {
                break;
            }
        }

        Ok(())
    }

    fn handle(&mut self, method: &str, parameters: Value) -> Result<Value> {
        match method {
            "initialize" => self.initialize(&parameters),
            "initialized" => {
                self.index_workspace()?;
                Ok(Value::Null)
            }
            "textDocument/didOpen" => {
                let parameters: DidOpenTextDocumentParams = serde_json::from_value(parameters)?;
                self.upsert(parameters.text_document.uri, parameters.text_document.text);
                Ok(Value::Null)
            }
            "textDocument/didChange" => {
                let parameters: DidChangeTextDocumentParams = serde_json::from_value(parameters)?;
                if let Some(change) = parameters.content_changes.into_iter().last() {
                    self.upsert(parameters.text_document.uri, change.text);
                }
                Ok(Value::Null)
            }
            "textDocument/didSave" => {
                let parameters: DidSaveTextDocumentParams = serde_json::from_value(parameters)?;
                if let Some(text) = parameters.text {
                    self.upsert(parameters.text_document.uri, text);
                } else {
                    self.reload(&parameters.text_document.uri)?;
                }
                Ok(Value::Null)
            }
            "textDocument/didClose" => {
                let parameters: DidCloseTextDocumentParams = serde_json::from_value(parameters)?;
                self.reload(&parameters.text_document.uri)?;
                Ok(Value::Null)
            }
            "workspace/didChangeWatchedFiles" => {
                let parameters: DidChangeWatchedFilesParams = serde_json::from_value(parameters)?;
                for change in parameters.changes {
                    if change.typ == lsp_types::FileChangeType::DELETED {
                        self.documents.remove(&change.uri);
                    } else {
                        self.reload(&change.uri)?;
                    }
                }
                Ok(Value::Null)
            }
            "textDocument/definition" => {
                let parameters: GotoDefinitionParams = serde_json::from_value(parameters)?;
                serde_json::to_value(self.definitions(
                    &parameters.text_document_position_params.text_document.uri,
                    parameters.text_document_position_params.position,
                ))
                .context("failed to serialize definitions")
            }
            "textDocument/references" => {
                let parameters: ReferenceParams = serde_json::from_value(parameters)?;
                serde_json::to_value(self.references(
                    &parameters.text_document_position.text_document.uri,
                    parameters.text_document_position.position,
                    parameters.context.include_declaration,
                ))
                .context("failed to serialize references")
            }
            "shutdown" => Ok(Value::Null),
            "exit" => Ok(Value::Null),
            _ => {
                if parameters == Value::Null {
                    bail!("unsupported request: {method}");
                }
                Ok(Value::Null)
            }
        }
    }

    fn initialize(&mut self, parameters: &Value) -> Result<Value> {
        self.root_path = parameters
            .get("workspaceFolders")
            .and_then(Value::as_array)
            .and_then(|folders| folders.first())
            .and_then(|folder| folder.get("uri"))
            .and_then(Value::as_str)
            .or_else(|| parameters.get("rootUri").and_then(Value::as_str))
            .map(str::parse::<Uri>)
            .transpose()
            .context("initialize request contained an invalid workspace URI")?
            .and_then(|uri| uri.to_file_path().ok());

        Ok(json!({
            "capabilities": {
                "positionEncoding": "utf-16",
                "textDocumentSync": {
                    "openClose": true,
                    "change": 1,
                    "save": {"includeText": true}
                },
                "definitionProvider": true,
                "referencesProvider": true
            },
            "serverInfo": {
                "name": "durable-task-language-server",
                "version": env!("CARGO_PKG_VERSION")
            }
        }))
    }

    fn index_workspace(&mut self) -> Result<()> {
        let Some(root_path) = self.root_path.clone() else {
            return Ok(());
        };

        for entry in WalkDir::new(&root_path)
            .follow_links(false)
            .into_iter()
            .filter_entry(is_indexable_entry)
        {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    eprintln!("failed to inspect workspace entry: {error}");
                    continue;
                }
            };
            if !entry.file_type().is_file() || !has_supported_extension(entry.path()) {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    eprintln!("failed to inspect {}: {error}", entry.path().display());
                    continue;
                }
            };
            if metadata.len() > MAX_SOURCE_FILE_SIZE {
                continue;
            }
            let text = match fs::read_to_string(entry.path()) {
                Ok(text) => text,
                Err(error) => {
                    eprintln!("failed to read {}: {error}", entry.path().display());
                    continue;
                }
            };
            let uri = Uri::from_file_path(entry.path()).map_err(|()| {
                anyhow::anyhow!("failed to convert {} to a file URI", entry.path().display())
            })?;
            self.upsert(uri, text);
        }

        Ok(())
    }

    fn upsert(&mut self, uri: Uri, text: String) {
        self.documents.insert(uri.clone(), Document::new(uri, text));
    }

    fn reload(&mut self, uri: &Uri) -> Result<()> {
        let Ok(path) = uri.to_file_path() else {
            return Ok(());
        };
        match fs::read_to_string(&path) {
            Ok(text) => self.upsert(uri.clone(), text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.documents.remove(uri);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("failed to read {}", path.display()));
            }
        }
        Ok(())
    }

    fn definitions(&self, uri: &Uri, position: Position) -> Vec<Location> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        let Some(offset) = document.offset_for_position(position) else {
            return Vec::new();
        };
        let Some(name) = self.reference_name_at(document, offset) else {
            return Vec::new();
        };
        let names = self.expanded_names(vec![name.to_owned()]);

        self.documents
            .values()
            .flat_map(|document| {
                document
                    .symbols
                    .iter()
                    .filter(|symbol| symbol.names.iter().any(|name| names.contains(name)))
                    .map(|symbol| Location {
                        uri: document.uri.clone(),
                        range: document.range_for_bytes(&symbol.selection),
                    })
            })
            .collect()
    }

    fn references(
        &self,
        uri: &Uri,
        position: Position,
        include_declaration: bool,
    ) -> Vec<Location> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        let Some(offset) = document.offset_for_position(position) else {
            return Vec::new();
        };

        let names = if let Some(symbol) = document.symbol_at(offset) {
            symbol.names.clone()
        } else if let Some(name) = self.reference_name_at(document, offset) {
            vec![name.to_owned()]
        } else {
            return Vec::new();
        };
        let names = self.expanded_names(names);

        let mut locations: Vec<_> = self
            .documents
            .values()
            .flat_map(|document| {
                document
                    .references
                    .iter()
                    .filter(|reference| names.contains(&reference.name))
                    .chain(document.python_names.references.iter().filter(|reference| {
                        self.resolve_python_name(document, &reference.name)
                            .is_some_and(|name| names.iter().any(|candidate| candidate == name))
                    }))
                    .map(|reference| Location {
                        uri: document.uri.clone(),
                        range: document.range_for_bytes(&reference.selection),
                    })
            })
            .collect();

        if include_declaration {
            locations.extend(self.documents.values().flat_map(|document| {
                document
                    .symbols
                    .iter()
                    .filter(|symbol| symbol.names.iter().any(|name| names.contains(name)))
                    .map(|symbol| Location {
                        uri: document.uri.clone(),
                        range: document.range_for_bytes(&symbol.selection),
                    })
            }));
        }

        locations
    }

    fn reference_name_at<'a>(&'a self, document: &'a Document, offset: usize) -> Option<&'a str> {
        if let Some(reference) = document.reference_at(offset) {
            return Some(&reference.name);
        }
        let reference = document
            .python_names
            .references
            .iter()
            .find(|reference| contains_offset(&reference.selection, offset))?;
        self.resolve_python_name(document, &reference.name)
    }

    fn resolve_python_name<'a>(&'a self, document: &'a Document, name: &str) -> Option<&'a str> {
        if let Some(value) = document.python_names.assignments.get(name) {
            return value.as_deref();
        }
        let (module, exported_name) = document.python_names.imports.get(name)?.as_ref()?;
        let module_file = format!("/{module}.py");
        let package_file = format!("/{module}/__init__.py");
        let mut matching_documents = self.documents.values().filter(|candidate| {
            candidate.uri.path().ends_with(&module_file)
                || candidate.uri.path().ends_with(&package_file)
        });
        let imported_document = matching_documents.next()?;
        if matching_documents.next().is_some() {
            return None;
        }
        imported_document
            .python_names
            .assignments
            .get(exported_name)?
            .as_deref()
    }

    fn expanded_names(&self, mut names: Vec<String>) -> Vec<String> {
        loop {
            let mut changed = false;
            for (target, alias) in self
                .documents
                .values()
                .flat_map(|document| &document.registration_aliases)
            {
                if names.contains(target) && !names.contains(alias) {
                    names.push(alias.clone());
                    changed = true;
                }
                if names.contains(alias) && !names.contains(target) {
                    names.push(target.clone());
                    changed = true;
                }
            }
            if !changed {
                return names;
            }
        }
    }
}

#[derive(Debug)]
struct Document {
    uri: Uri,
    text: String,
    line_starts: Vec<usize>,
    symbols: Vec<Symbol>,
    references: Vec<Reference>,
    registration_aliases: Vec<(String, String)>,
    python_names: PythonNames,
}

impl Document {
    fn new(uri: Uri, text: String) -> Self {
        let line_starts = line_starts(&text);
        let (symbols, references, registration_aliases) = analyze(&text);
        let python_names = if uri.path().ends_with(".py") {
            PythonNames::parse(&text)
        } else {
            PythonNames::default()
        };
        Self {
            uri,
            text,
            line_starts,
            symbols,
            references,
            registration_aliases,
            python_names,
        }
    }

    fn offset_for_position(&self, position: Position) -> Option<usize> {
        let line_start = *self.line_starts.get(position.line as usize)?;
        let line_end = self
            .text
            .get(line_start..)?
            .find('\n')
            .map_or(self.text.len(), |relative| line_start + relative);
        let line = self.text.get(line_start..line_end)?;
        let mut utf16_column = 0_u32;
        for (byte_offset, character) in line.char_indices() {
            if utf16_column >= position.character {
                return Some(line_start + byte_offset);
            }
            utf16_column += character.len_utf16() as u32;
        }
        (utf16_column == position.character).then_some(line_end)
    }

    fn position_for_offset(&self, offset: usize) -> Position {
        let offset = offset.min(self.text.len());
        let line = self.line_starts.partition_point(|start| *start <= offset) - 1;
        let line_start = self.line_starts[line];
        let character = self.text[line_start..offset].encode_utf16().count();
        Position::new(line as u32, character as u32)
    }

    fn range_for_bytes(&self, range: &ByteRange<usize>) -> Range {
        Range::new(
            self.position_for_offset(range.start),
            self.position_for_offset(range.end),
        )
    }

    fn symbol_at(&self, offset: usize) -> Option<&Symbol> {
        self.symbols
            .iter()
            .find(|symbol| contains_offset(&symbol.selection, offset))
    }

    fn reference_at(&self, offset: usize) -> Option<&Reference> {
        self.references
            .iter()
            .find(|reference| contains_offset(&reference.selection, offset))
    }
}

#[derive(Debug)]
struct Symbol {
    names: Vec<String>,
    selection: ByteRange<usize>,
}

#[derive(Clone, Debug)]
struct Reference {
    name: String,
    selection: ByteRange<usize>,
}

#[derive(Debug)]
struct StringLiteral {
    value: String,
    selection: ByteRange<usize>,
    end: usize,
}

#[derive(Debug, Default)]
struct PythonNames {
    assignments: HashMap<String, Option<String>>,
    imports: HashMap<String, Option<(String, String)>>,
    references: Vec<Reference>,
}

impl PythonNames {
    fn parse(source: &str) -> Self {
        static NON_CODE: OnceLock<Regex> = OnceLock::new();
        static ASSIGNMENT: OnceLock<Regex> = OnceLock::new();
        static STRING_VALUE: OnceLock<Regex> = OnceLock::new();
        static IMPORT: OnceLock<Regex> = OnceLock::new();
        static CALL: OnceLock<Regex> = OnceLock::new();
        let non_code = NON_CODE.get_or_init(|| {
            Regex::new(r#"(?s)#[^\r\n]*|"""(?:\\.|[^\\])*?"""|'''(?:\\.|[^\\])*?'''|"(?:\\.|[^"\\\r\n])*"|'(?:\\.|[^'\\\r\n])*'"#)
                .expect("Python comment and string regex must be valid")
        });
        let assignment = ASSIGNMENT.get_or_init(|| {
            Regex::new(r"(?m)^([A-Za-z_]\w*)[ \t]*(?::[^=\r\n]+)?=(?:[^=\r\n][^\r\n]*)?\r?$")
                .expect("Python assignment regex must be valid")
        });
        let string_value = STRING_VALUE.get_or_init(|| {
            Regex::new(r#"^[ \t]*(?:"([^"\\]*)"|'([^'\\]*)')[ \t]*(?:#.*)?\r?$"#)
                .expect("Python constant value regex must be valid")
        });
        let import = IMPORT.get_or_init(|| {
            Regex::new(
                r"(?m)^from[ \t]+([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)[ \t]+import[ \t]+([^\r\n]+)",
            )
            .expect("Python import regex must be valid")
        });
        let call = CALL.get_or_init(|| {
            Regex::new(r"\b([A-Za-z_]\w*)\s*\.\s*([A-Za-z_]\w*)\s*\(\s*(?:(orchestrator|orchestration_name)\s*=\s*)?([A-Za-z_]\w*)\s*[,)]")
                .expect("Python Durable Task call regex must be valid")
        });
        // Preserve byte offsets so captures can refer back to the original document.
        let code = non_code.replace_all(source, |captures: &regex::Captures<'_>| {
            captures[0]
                .bytes()
                .map(|byte| if byte == b'\n' { '\n' } else { ' ' })
                .collect::<String>()
        });
        let mut names = Self::default();

        for captures in assignment.captures_iter(&code) {
            let (Some(statement), Some(name)) = (captures.get(0), captures.get(1)) else {
                continue;
            };
            let Some((_, value)) = source[statement.start()..]
                .lines()
                .next()
                .and_then(|line| line.split_once('='))
            else {
                continue;
            };
            let value = string_value
                .captures(value)
                .and_then(|captures| captures.get(1).or_else(|| captures.get(2)))
                .map(|value| value.as_str().to_owned());
            names
                .assignments
                .entry(name.as_str().to_owned())
                .and_modify(|value| *value = None)
                .or_insert(value);
        }

        for captures in import.captures_iter(&code) {
            let (_, [module, imported_names]) = captures.extract();
            let module = module.replace('.', "/");
            for item in imported_names.split(',') {
                let mut parts = item.split_whitespace();
                let Some(exported_name) = parts.next() else {
                    continue;
                };
                let local_name = match (parts.next(), parts.next(), parts.next()) {
                    (None, None, None) => exported_name,
                    (Some("as"), Some(alias), None) => alias,
                    _ => continue,
                };
                names
                    .imports
                    .entry(local_name.to_owned())
                    .and_modify(|binding| *binding = None)
                    .or_insert_with(|| Some((module.clone(), exported_name.to_owned())));
            }
        }

        for captures in call.captures_iter(&code) {
            let (Some(receiver), Some(method), Some(argument)) =
                (captures.get(1), captures.get(2), captures.get(4))
            else {
                continue;
            };
            let method = method.as_str();
            let is_durable = if method == "schedule" {
                is_durable_schedule_receiver(receiver.as_str())
            } else {
                let method = normalize_method_name(method);
                symbolic_argument_index(&method) == Some(0) && !is_registration_method(&method)
            };
            if is_durable
                && source[argument.end()..]
                    .trim_start()
                    .starts_with([',', ')'])
            {
                names.references.push(Reference {
                    name: argument.as_str().to_owned(),
                    selection: argument.range(),
                });
            }
        }
        names
    }
}

fn analyze(source: &str) -> (Vec<Symbol>, Vec<Reference>, Vec<(String, String)>) {
    let literals = string_literals(source);
    let mut symbols = declared_symbols(source, &literals);
    let mut references = Vec::new();
    let mut registration_aliases = Vec::new();

    for literal in &literals {
        let Some(context) = durable_reference_context(source, literal) else {
            continue;
        };
        references.push(Reference {
            name: literal.value.clone(),
            selection: literal.selection.clone(),
        });

        if context.is_registration
            && let Some(target) = registration_target(source, literal.end)
        {
            registration_aliases.push((target, literal.value.clone()));
        }
    }

    for (target, alias) in &registration_aliases {
        if let Some(symbol) = symbols
            .iter_mut()
            .find(|symbol| symbol.names.iter().any(|name| name == target))
            && !symbol.names.contains(alias)
        {
            symbol.names.push(alias.clone());
        }
    }

    (symbols, references, registration_aliases)
}

fn declared_symbols(source: &str, literals: &[StringLiteral]) -> Vec<Symbol> {
    let mut symbols = Vec::new();
    for pattern in declaration_patterns() {
        for captures in pattern.captures_iter(source) {
            let Some(identifier) = captures.get(1) else {
                continue;
            };
            if literals.iter().any(|literal| {
                ranges_overlap(&literal.selection, &(identifier.start()..identifier.end()))
            }) {
                continue;
            }

            let mut names = vec![identifier.as_str().to_string()];
            for alias in attribute_aliases(source, identifier.start()) {
                if !names.contains(&alias) {
                    names.push(alias);
                }
            }
            symbols.push(Symbol {
                names,
                selection: identifier.start()..identifier.end(),
            });
        }
    }
    symbols.sort_by_key(|symbol| symbol.selection.start);
    symbols.dedup_by(|left, right| left.selection == right.selection);
    symbols
}

fn declaration_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?m)\b(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(",
            r"(?m)\bfunction\s*\*?\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*\(",
            r"(?m)\bfunc\s+(?:\([^\n)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)\s*\(",
            r"(?m)\b(?:class|record|struct)\s+([A-Za-z_][A-Za-z0-9_]*)\b",
            r"(?m)\b(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*=\s*(?:async\s*)?(?:function\b|\([^;\n]*\)\s*=>|[A-Za-z_$][A-Za-z0-9_$]*\s*=>)",
            r"(?m)^[\t ]*(?:(?:public|private|protected|internal|static|virtual|override|sealed|abstract|async|partial|final|synchronized|native|default|extern|unsafe|new)\s+)*(?:[A-Za-z_][A-Za-z0-9_.<>,?\[\] ]*\s+)([A-Za-z_][A-Za-z0-9_]*)\s*(?:<[^\n>{}]+>)?\s*\(",
        ]
        .into_iter()
        .map(|pattern| Regex::new(pattern).expect("declaration regex must be valid"))
        .collect()
    })
}

fn attribute_aliases(source: &str, symbol_start: usize) -> Vec<String> {
    static ATTRIBUTE: OnceLock<Regex> = OnceLock::new();
    let attribute = ATTRIBUTE.get_or_init(|| {
        Regex::new(
            r#"(?im)^[ \t]*(?:\[[ \t]*|@)(?:[A-Za-z_]\w*\.)*(?:Function|FunctionName|Orchestration|Activity)\s*\(\s*"([A-Za-z_][A-Za-z0-9_.:-]*)""#,
        )
        .expect("attribute regex must be valid")
    });
    let lookbehind_start = next_char_boundary(source, symbol_start.saturating_sub(500));
    let prefix_start = source[..symbol_start]
        .rfind(|character| character == '}' || character == ';')
        .map_or(lookbehind_start, |offset| offset + 1)
        .max(lookbehind_start);
    attribute
        .captures_iter(&source[prefix_start..symbol_start])
        .filter_map(|captures| captures.get(1).map(|alias| alias.as_str().to_string()))
        .collect()
}

#[derive(Debug)]
struct ReferenceContext {
    is_registration: bool,
}

fn durable_reference_context(source: &str, literal: &StringLiteral) -> Option<ReferenceContext> {
    static SCHEDULE: OnceLock<Regex> = OnceLock::new();
    let schedule = SCHEDULE.get_or_init(|| {
        Regex::new(r"\b([A-Za-z_]\w*)\s*\.\s*schedule\s*$").expect("schedule regex must be valid")
    });
    static PROPERTY: OnceLock<Regex> = OnceLock::new();
    let property = PROPERTY.get_or_init(|| {
        Regex::new(r"(?i)(?:orchestration_?name|operation_?name)\s*(?:=|:)\s*$")
            .expect("property regex must be valid")
    });
    let literal_start = literal.selection.start;
    let prefix_start = next_char_boundary(source, literal_start.saturating_sub(120));
    if property.is_match(&source[prefix_start..literal_start]) {
        return Some(ReferenceContext {
            is_registration: false,
        });
    }

    let open_parenthesis = enclosing_open_parenthesis(source, literal_start)?;
    let method = method_before_parenthesis(source, open_parenthesis)?;
    if method == "schedule" {
        let receiver_start = next_char_boundary(source, open_parenthesis.saturating_sub(160));
        let argument = source[open_parenthesis + 1..literal_start - 1].trim();
        let is_name_argument = argument.is_empty()
            || argument
                .strip_suffix('=')
                .is_some_and(|name| name.trim_end() == "orchestrator");
        let is_durable_receiver = schedule
            .captures(&source[receiver_start..open_parenthesis])
            .and_then(|captures| captures.get(1))
            .is_some_and(|receiver| is_durable_schedule_receiver(receiver.as_str()));
        return (is_durable_receiver
            && is_name_argument
            && source[literal.end..].trim_start().starts_with([',', ')']))
        .then_some(ReferenceContext {
            is_registration: false,
        });
    }
    let argument_index = argument_index(&source[open_parenthesis + 1..literal_start]);
    let normalized = normalize_method_name(method);
    let expected_argument = symbolic_argument_index(&normalized)?;
    (argument_index == expected_argument).then_some(ReferenceContext {
        is_registration: is_registration_method(&normalized),
    })
}

fn is_durable_schedule_receiver(receiver: &str) -> bool {
    matches!(receiver, "context" | "ctx" | "durable_client")
}

fn symbolic_argument_index(method: &str) -> Option<usize> {
    let first_argument_methods = [
        "scheduleneworchestrationinstance",
        "scheduleneworchestrationinstanceasync",
        "scheduleneworchestration",
        "schedulenewworkflow",
        "scheduleworkflow",
        "startworkflow",
        "startnew",
        "callactivity",
        "callactivityasync",
        "callactivitywithretry",
        "callactivitywithretryasync",
        "callsuborchestrator",
        "callsuborchestratorasync",
        "callsuborchestratorwithretry",
        "callsuborchestratorwithretryasync",
        "createsuborchestrationinstance",
        "createsuborchestrationinstanceasync",
        "addorchestrator",
        "addorchestration",
        "addactivity",
        "registerorchestrator",
        "registerorchestration",
        "registeractivity",
        "entityinstanceid",
    ];
    if first_argument_methods.contains(&method) {
        return Some(0);
    }
    ["signalentity", "callentity"]
        .contains(&method)
        .then_some(1)
}

fn is_registration_method(method: &str) -> bool {
    method.starts_with("add") || method.starts_with("register")
}

fn normalize_method_name(method: &str) -> String {
    method
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn enclosing_open_parenthesis(source: &str, before: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for (offset, byte) in source[..before].bytes().enumerate().rev() {
        match byte {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' if depth > 0 => depth -= 1,
            b'(' if depth == 0 => return Some(offset),
            b';' if depth == 0 => return None,
            _ => {}
        }
    }
    None
}

fn method_before_parenthesis(source: &str, open_parenthesis: usize) -> Option<&str> {
    static METHOD: OnceLock<Regex> = OnceLock::new();
    let method = METHOD.get_or_init(|| {
        Regex::new(r"([A-Za-z_][A-Za-z0-9_]*)\s*(?:<[^;\n()]*>)?\s*$")
            .expect("method regex must be valid")
    });
    let start = next_char_boundary(source, open_parenthesis.saturating_sub(160));
    method
        .captures(&source[start..open_parenthesis])
        .and_then(|captures| captures.get(1))
        .map(|capture| capture.as_str())
}

fn argument_index(arguments_before_literal: &str) -> usize {
    let mut index = 0;
    let mut depth = 0_usize;
    let mut quote = None;
    let mut escaped = false;
    for character in arguments_before_literal.chars() {
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active_quote {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' | '`' => quote = Some(character),
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => index += 1,
            _ => {}
        }
    }
    index
}

fn registration_target(source: &str, literal_end: usize) -> Option<String> {
    static TARGET: OnceLock<Regex> = OnceLock::new();
    let target = TARGET.get_or_init(|| {
        Regex::new(r"^\s*,\s*(?:typeof\s*\(\s*)?([A-Za-z_$][A-Za-z0-9_$]*)")
            .expect("registration target regex must be valid")
    });
    let search_end = previous_char_boundary(source, source.len().min(literal_end + 160));
    target
        .captures(&source[literal_end..search_end])
        .and_then(|captures| captures.get(1))
        .map(|target| target.as_str().to_string())
}

fn string_literals(source: &str) -> Vec<StringLiteral> {
    let bytes = source.as_bytes();
    let mut literals = Vec::new();
    let mut offset = 0;

    while offset < bytes.len() {
        if bytes[offset] == b'/' && bytes.get(offset + 1) == Some(&b'/') {
            offset = source[offset..]
                .find('\n')
                .map_or(bytes.len(), |relative| offset + relative + 1);
            continue;
        }
        if bytes[offset] == b'/' && bytes.get(offset + 1) == Some(&b'*') {
            offset = source[offset + 2..]
                .find("*/")
                .map_or(bytes.len(), |relative| offset + relative + 4);
            continue;
        }
        if bytes[offset] == b'#' {
            offset = source[offset..]
                .find('\n')
                .map_or(bytes.len(), |relative| offset + relative + 1);
            continue;
        }
        if !matches!(bytes[offset], b'\'' | b'"' | b'`') {
            offset += 1;
            continue;
        }

        let quote = bytes[offset];
        let content_start = offset + 1;
        let mut cursor = content_start;
        while cursor < bytes.len() {
            if bytes[cursor] == b'\\' {
                cursor = (cursor + 2).min(bytes.len());
                continue;
            }
            if bytes[cursor] == quote {
                let value = source[content_start..cursor].to_string();
                if !value.is_empty() && !value.contains(['\n', '\r']) {
                    literals.push(StringLiteral {
                        value,
                        selection: content_start..cursor,
                        end: cursor + 1,
                    });
                }
                cursor += 1;
                break;
            }
            cursor += 1;
        }
        offset = cursor.max(content_start);
    }

    literals
}

fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    starts.extend(
        text.match_indices('\n')
            .map(|(offset, _)| offset + 1)
            .filter(|offset| *offset <= text.len()),
    );
    starts
}

fn contains_offset(range: &ByteRange<usize>, offset: usize) -> bool {
    range.start <= offset && offset <= range.end
}

fn ranges_overlap(left: &ByteRange<usize>, right: &ByteRange<usize>) -> bool {
    left.start < right.end && right.start < left.end
}

fn next_char_boundary(source: &str, mut offset: usize) -> usize {
    while offset < source.len() && !source.is_char_boundary(offset) {
        offset += 1;
    }
    offset
}

fn previous_char_boundary(source: &str, mut offset: usize) -> usize {
    while offset > 0 && !source.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn has_supported_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "cs" | "go" | "java" | "js" | "jsx" | "mjs" | "mts" | "py" | "ts" | "tsx"
            )
        })
}

fn is_indexable_entry(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return true;
    }
    !matches!(
        entry.file_name().to_str(),
        Some(".git" | ".hg" | ".svn" | "node_modules" | "target" | "vendor" | ".venv" | "venv")
    )
}

fn read_message(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let mut content_length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            return Ok(None);
        }
        let header = header.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length:") {
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .context("invalid Content-Length header")?,
            );
        }
    }

    let Some(content_length) = content_length else {
        bail!("language server message had no Content-Length header");
    };
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .context("failed to parse language server message")
        .map(Some)
}

fn write_message(writer: &mut impl Write, message: &Value) -> Result<()> {
    let body = serde_json::to_vec(message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(source: &str) -> Document {
        Document::new(
            "file:///workspace/test.cs"
                .parse()
                .expect("test URI must be valid"),
            source.to_string(),
        )
    }

    #[test]
    fn indexes_csharp_orchestration_calls() {
        let source = r#"
[Function("OrderWorkflow")]
public static async Task RunOrder(TaskOrchestrationContext context)
{
    await context.CallActivityAsync("ChargeCard", input);
}

public static Task ChargeCard(string input) => Task.CompletedTask;

await client.ScheduleNewOrchestrationInstanceAsync("OrderWorkflow", order);
Console.WriteLine("OrderWorkflow");
"#;
        let document = document(source);

        assert_eq!(
            document
                .references
                .iter()
                .map(|reference| reference.name.as_str())
                .collect::<Vec<_>>(),
            ["ChargeCard", "OrderWorkflow"]
        );
        let workflow = document
            .symbols
            .iter()
            .find(|symbol| symbol.names.iter().any(|name| name == "RunOrder"))
            .expect("workflow method should be indexed");
        assert!(workflow.names.contains(&"OrderWorkflow".to_string()));
    }

    #[test]
    fn maps_registration_aliases_to_functions() {
        let source = r#"
const chargeCard = async (input) => input;
worker.addActivity("billing.charge", chargeCard);
await context.callActivity("billing.charge", order);
"#;
        let document = document(source);
        let symbol = document
            .symbols
            .iter()
            .find(|symbol| symbol.names.iter().any(|name| name == "chargeCard"))
            .expect("activity should be indexed");
        assert!(symbol.names.contains(&"billing.charge".to_string()));
        assert_eq!(document.references.len(), 2);
    }

    #[test]
    fn ignores_non_symbolic_arguments_and_comments() {
        let source = r#"
// client.scheduleNewOrchestration("CommentedOut")
client.scheduleNewOrchestration("RealWorkflow", "ordinary input");
print("RealWorkflow");
"#;
        let document = document(source);
        assert_eq!(document.references.len(), 1);
        assert_eq!(document.references[0].name, "RealWorkflow");
    }

    #[test]
    fn converts_utf16_positions() {
        let document = document("😀 client.scheduleNewOrchestration(\"Workflow\")\n");
        let offset = document
            .text
            .find("Workflow")
            .expect("workflow literal should exist");
        let position = document.position_for_offset(offset);
        assert_eq!(document.offset_for_position(position), Some(offset));
        assert_eq!(
            position.character as usize,
            "😀 client.scheduleNewOrchestration(\""
                .encode_utf16()
                .count()
        );
    }

    #[test]
    fn resolves_definitions_and_reverse_references_across_documents() {
        let declaration_uri: Uri = "file:///workspace/workflow.cs"
            .parse()
            .expect("test URI must be valid");
        let caller_uri: Uri = "file:///workspace/caller.cs"
            .parse()
            .expect("test URI must be valid");
        let declaration = r#"public static Task OrderWorkflow() => Task.CompletedTask;"#;
        let caller = r#"await client.ScheduleNewOrchestrationInstanceAsync("OrderWorkflow");"#;
        let mut server = Server::default();
        server.upsert(declaration_uri.clone(), declaration.to_string());
        server.upsert(caller_uri.clone(), caller.to_string());

        let caller_document = server
            .documents
            .get(&caller_uri)
            .expect("caller should be indexed");
        let reference_offset = caller
            .find("OrderWorkflow")
            .expect("reference should exist");
        let definitions = server.definitions(
            &caller_uri,
            caller_document.position_for_offset(reference_offset),
        );
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].uri, declaration_uri);

        let declaration_document = server
            .documents
            .get(&declaration_uri)
            .expect("declaration should be indexed");
        let declaration_offset = declaration
            .find("OrderWorkflow")
            .expect("declaration should exist");
        let references = server.references(
            &declaration_uri,
            declaration_document.position_for_offset(declaration_offset),
            false,
        );
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].uri, caller_uri);
    }

    #[test]
    fn resolves_registration_aliases_across_documents() {
        let declaration_uri: Uri = "file:///workspace/activity.ts"
            .parse()
            .expect("test URI must be valid");
        let registration_uri: Uri = "file:///workspace/worker.ts"
            .parse()
            .expect("test URI must be valid");
        let caller_uri: Uri = "file:///workspace/orchestrator.ts"
            .parse()
            .expect("test URI must be valid");
        let declaration = "export async function chargeCard() {}";
        let registration = r#"worker.addActivity("billing.charge", chargeCard);"#;
        let caller = r#"await context.callActivity("billing.charge", order);"#;
        let mut server = Server::default();
        server.upsert(declaration_uri.clone(), declaration.to_string());
        server.upsert(registration_uri, registration.to_string());
        server.upsert(caller_uri.clone(), caller.to_string());

        let caller_document = server
            .documents
            .get(&caller_uri)
            .expect("caller should be indexed");
        let reference_offset = caller
            .find("billing.charge")
            .expect("reference should exist");
        let definitions = server.definitions(
            &caller_uri,
            caller_document.position_for_offset(reference_offset),
        );
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].uri, declaration_uri);
    }

    #[test]
    fn handles_unicode_at_bounded_search_windows() {
        let method = "client.schedule_new_orchestration";
        let padding = " ".repeat(158 - method.len());
        let source = format!("—{padding}{method}(\"OrderWorkflow\")\n");
        let document = document(&source);
        assert_eq!(document.references.len(), 1);
        assert_eq!(document.references[0].name, "OrderWorkflow");
    }

    #[test]
    fn navigates_schedule_literals_to_python_orchestration_triggers() -> Result<()> {
        let caller_uri: Uri = "file:///workspace/client.py".parse()?;
        let worker_uri: Uri = "file:///workspace/worker.py".parse()?;
        let mut server = Server::default();
        server.upsert(
            caller_uri.clone(),
            concat!(
                "context.schedule(\"ping\", payload=\"ping\")\n",
                "await durable_client.schedule(orchestrator = \"ping\")\n",
                "calendar.schedule(\"ping\")\n",
                "context.schedule(payload=\"ping\")\n",
                "context.schedule(\"ping\" + suffix)\n",
            )
            .into(),
        );
        server.upsert(
            worker_uri.clone(),
            "@bp.orchestration_trigger(context_name=\"context\")\ndef ping(context):\n    pass\n"
                .into(),
        );

        let definitions = server.definitions(&caller_uri, Position::new(0, 19));
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].uri, worker_uri);
        assert_eq!(definitions[0].range.start, Position::new(1, 4));

        let references = server.references(&worker_uri, Position::new(1, 4), false);
        assert_eq!(references.len(), 2);
        assert!(references.iter().all(|location| location.uri == caller_uri));
        Ok(())
    }

    #[test]
    fn navigates_local_and_imported_python_constants() -> Result<()> {
        let caller_uri: Uri = "file:///workspace/api/scp/client.py".parse()?;
        let worker_uri: Uri = "file:///workspace/api/scp/worker/blueprint.py".parse()?;
        let mut server = Server::default();
        server.upsert(
            caller_uri.clone(),
            concat!(
                "from scp.worker.blueprint import PING_ORCHESTRATOR as PING\n",
                "LOCAL_PING: str = 'ping' # trigger name\n",
                "DYNAMIC = compute_name()\n",
                "REASSIGNED = 'ping'\n",
                "REASSIGNED = compute_name()\n",
                "await durable_client.schedule(PING, instance_id=instance_id)\n",
                "context.schedule(orchestrator=LOCAL_PING)\n",
                "context.schedule(DYNAMIC)\n",
                "context.schedule(REASSIGNED)\n",
                "calendar.schedule(PING)\n",
                "context.schedule(PING + suffix)\n",
                "context.schedule(payload=PING)\n",
                "# context.schedule(PING)\n",
                "\"\"\"Example:\ncontext.schedule(PING)\n\"\"\"\n",
            )
            .into(),
        );
        server.upsert(
            worker_uri.clone(),
            concat!(
                "PING_ORCHESTRATOR = \"ping\"\n",
                "@bp.orchestration_trigger(context_name=\"context\")\n",
                "def ping(context):\n    pass\n",
            )
            .into(),
        );

        let definitions = server.definitions(&caller_uri, Position::new(5, 30));
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].uri, worker_uri);
        assert_eq!(definitions[0].range.start, Position::new(2, 4));
        let references = server.references(&worker_uri, Position::new(2, 4), false);
        assert_eq!(references.len(), 2);
        assert_eq!(references[0].range.start.line, 5);
        assert_eq!(references[1].range.start.line, 6);

        server.upsert(
            worker_uri,
            "PING_ORCHESTRATOR = compute_name()\ndef ping(context):\n    pass\n".into(),
        );
        assert!(
            server
                .definitions(&caller_uri, Position::new(5, 30))
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn activity_call_does_not_name_the_following_orchestration() -> Result<()> {
        let worker_uri: Uri = "file:///workspace/blueprint.py".parse()?;
        let caller_uri: Uri = "file:///workspace/client.py".parse()?;
        let mut server = Server::default();
        server.upsert(
            worker_uri.clone(),
            concat!(
                "PING_ORCHESTRATOR = 'ping_orchestrator'\n",
                "def ping_orchestration(context):\n",
                "    result = yield context.call_activity(\"ping_activity\", context.get_input())\n",
                "    return result\n\n",
                "@bp.orchestration_trigger(context_name=\"context\")\n",
                "def ping_orchestrator(context):\n",
                "    return (yield from ping_orchestration(context))\n\n",
                "@bp.activity_trigger(input_name=\"payload\")\n",
                "async def ping_activity(payload):\n",
                "    pass\n",
            )
            .into(),
        );
        server.upsert(
            caller_uri.clone(),
            "from blueprint import PING_ORCHESTRATOR\nawait durable_client.schedule(PING_ORCHESTRATOR)\n"
                .into(),
        );

        let definitions = server.definitions(&worker_uri, Position::new(2, 44));
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].uri, worker_uri);
        assert_eq!(definitions[0].range.start, Position::new(10, 10));

        let references = server.references(&worker_uri, Position::new(10, 10), false);
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].uri, worker_uri);
        assert_eq!(references[0].range.start.line, 2);

        let definitions = server.definitions(&caller_uri, Position::new(1, 30));
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].uri, worker_uri);
        assert_eq!(definitions[0].range.start, Position::new(6, 4));
        Ok(())
    }
}
