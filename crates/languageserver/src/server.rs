use crate::assist::{code_actions, signature_help};
use crate::completion::{
    CompletionSite, CompletionSnapshot, completion_scoped, detect_completion_site,
    extract_dot_receiver_chain, extract_scoped_prefix, format_module_inst_text, is_variable,
    resolve_completion_item, resolve_member_chain, scope_range, site_allows_keyword,
    site_allows_symbol, visible_in,
};
use crate::coordinates::{apply_content_changes, byte_range, parser_column, utf16_column};
use crate::hover::{EvaluatedInfo, component_documentation, hover_at, symbol_at_finder};
use crate::incremental::LsIncrementalMap;
use crate::insights::{
    IrInsights, call_hierarchy_incoming, call_hierarchy_outgoing, code_lenses,
    inactive_ifdef_diagnostics, inlay_hints, prepare_call_hierarchy, resolve_code_lens,
    resolve_include_target, resolve_inlay_hint, resolve_sv_definition,
};
use crate::keyword::KEYWORDS;
use crate::navigation::{
    is_valid_veryl_identifier, prepare_rename_symbol, rename_symbol, resolve_declaration_symbol,
    resolve_implementation_symbols, resolve_type_definition_symbols,
};
use crate::outline::{
    document_highlights, document_links, document_symbols, folding_ranges, range_formatting_edits,
    selection_ranges,
};
pub use crate::semantic_tokens::semantic_legend;
use crate::semantic_tokens::{
    collect_semantic_tokens, collect_semantic_tokens_range, is_keyword_token,
};
use async_channel::Receiver;
use dashmap::DashMap;
use futures::executor::block_on;
use ropey::Rope;
use serde_json::json;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::rc::Rc;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tower_lsp_server::Client;
use tower_lsp_server::ls_types::ClientCapabilities;
use tower_lsp_server::ls_types::Uri as Url;
use tower_lsp_server::ls_types::request::{
    GotoDeclarationResponse, GotoImplementationResponse, GotoTypeDefinitionResponse,
};
use tower_lsp_server::ls_types::*;
use veryl_analyzer::namespace::Namespace;
use veryl_analyzer::reference_table::{self, ReferenceCandidate};
use veryl_analyzer::scope;
use veryl_analyzer::symbol::SymbolKind as VerylSymbolKind;
use veryl_analyzer::symbol::{Symbol, SymbolId, TbComponentKind, peek_symbol_id};
use veryl_analyzer::symbol_table::{self, Import, PendingWatermark};
use veryl_analyzer::{Analyzer, AnalyzerError, Context, component_manifest_table, fragment_cache};
use veryl_formatter::Formatter;
use veryl_metadata::{ComponentManifest, Metadata, MetadataError};
use veryl_parser::resource_table::{self, PathId, StrId};
use veryl_parser::token_range::TokenRange;
use veryl_parser::veryl_grammar_trait::Veryl;
use veryl_parser::veryl_token::{Token, TokenSource, is_anonymous_text};
use veryl_parser::veryl_walker::VerylWalker;
use veryl_parser::{Finder, Parser, ParserError};
use veryl_path::PathSet;

const REFERENCE_REFRESH_DELAY: Duration = Duration::from_millis(100);

#[derive(Default, Clone)]
pub struct Capability {
    pub work_done_progress: bool,
    pub semantic_tokens_refresh: bool,
    pub completion_snippet_support: bool,
    pub completion_resolve_support: bool,
    pub definition_link_support: bool,
    pub declaration_link_support: bool,
    pub type_definition_link_support: bool,
    pub implementation_link_support: bool,
    pub hierarchical_document_symbol: bool,
    pub code_action_literal_support: bool,
    pub workspace_symbol_resolve_support: bool,
    pub code_lens_refresh: bool,
    pub inlay_hint_refresh: bool,
}

impl From<ClientCapabilities> for Capability {
    fn from(value: ClientCapabilities) -> Self {
        let work_done_progress = value
            .window
            .as_ref()
            .and_then(|x| x.work_done_progress)
            .unwrap_or(false);

        let workspace = value.workspace.as_ref();
        let semantic_tokens_refresh = workspace
            .and_then(|w| w.semantic_tokens.as_ref())
            .and_then(|t| t.refresh_support)
            .unwrap_or(false);
        let workspace_symbol_resolve_support = workspace
            .and_then(|w| w.symbol.as_ref())
            .and_then(|s| s.resolve_support.as_ref())
            .is_some_and(|r| !r.properties.is_empty());
        let code_lens_refresh = workspace
            .and_then(|w| w.code_lens.as_ref())
            .and_then(|c| c.refresh_support)
            .unwrap_or(false);
        let inlay_hint_refresh = workspace
            .and_then(|w| w.inlay_hint.as_ref())
            .and_then(|h| h.refresh_support)
            .unwrap_or(false);

        let td = value.text_document.as_ref();
        let completion_item = td
            .and_then(|t| t.completion.as_ref())
            .and_then(|c| c.completion_item.as_ref());
        let completion_snippet_support = completion_item
            .and_then(|c| c.snippet_support)
            .unwrap_or(false);
        let completion_resolve_support = completion_item
            .and_then(|c| c.resolve_support.as_ref())
            .is_some_and(|r| !r.properties.is_empty());
        let definition_link_support = td
            .and_then(|t| t.definition.as_ref())
            .and_then(|d| d.link_support)
            .unwrap_or(false);
        let declaration_link_support = td
            .and_then(|t| t.declaration.as_ref())
            .and_then(|d| d.link_support)
            .unwrap_or(false);
        let type_definition_link_support = td
            .and_then(|t| t.type_definition.as_ref())
            .and_then(|d| d.link_support)
            .unwrap_or(false);
        let implementation_link_support = td
            .and_then(|t| t.implementation.as_ref())
            .and_then(|d| d.link_support)
            .unwrap_or(false);
        let hierarchical_document_symbol = td
            .and_then(|t| t.document_symbol.as_ref())
            .and_then(|d| d.hierarchical_document_symbol_support)
            .unwrap_or(false);
        let code_action_literal_support = td
            .and_then(|t| t.code_action.as_ref())
            .and_then(|c| c.code_action_literal_support.as_ref())
            .is_some();

        Self {
            work_done_progress,
            semantic_tokens_refresh,
            completion_snippet_support,
            completion_resolve_support,
            definition_link_support,
            declaration_link_support,
            type_definition_link_support,
            implementation_link_support,
            hierarchical_document_symbol,
            code_action_literal_support,
            workspace_symbol_resolve_support,
            code_lens_refresh,
            inlay_hint_refresh,
        }
    }
}

pub enum MsgToServer {
    Initialize {
        capability: Capability,
    },
    DidOpen {
        url: Url,
        text: String,
        version: i32,
    },
    DidChange {
        url: Url,
        changes: Vec<TextDocumentContentChangeEvent>,
        version: i32,
    },
    DidClose {
        url: Url,
    },
    DiskSourcesChanged(Vec<Url>),
    DidChangeWorkspaceFolders {
        added: Vec<WorkspaceFolder>,
        removed: Vec<WorkspaceFolder>,
    },
    DidChangeConfiguration(ServerConfigItem),
    WillDeleteFile {
        url: Url,
    },
    Completion {
        url: Url,
        line: usize,
        column: usize,
        context: Option<CompletionContext>,
        reply: oneshot::Sender<Option<CompletionResponse>>,
    },
    CompletionResolve {
        item: Box<CompletionItem>,
        reply: oneshot::Sender<CompletionItem>,
    },
    GotoDeclaration {
        url: Url,
        line: usize,
        column: usize,
        reply: oneshot::Sender<Option<GotoDeclarationResponse>>,
    },
    GotoDefinition {
        url: Url,
        line: usize,
        column: usize,
        reply: oneshot::Sender<Option<GotoDefinitionResponse>>,
    },
    GotoTypeDefinition {
        url: Url,
        line: usize,
        column: usize,
        reply: oneshot::Sender<Option<GotoTypeDefinitionResponse>>,
    },
    GotoImplementation {
        url: Url,
        line: usize,
        column: usize,
        reply: oneshot::Sender<Option<GotoImplementationResponse>>,
    },
    DocumentSymbol {
        url: Url,
        reply: oneshot::Sender<Option<DocumentSymbolResponse>>,
    },
    DocumentHighlight {
        url: Url,
        line: usize,
        column: usize,
        reply: oneshot::Sender<Option<Vec<DocumentHighlight>>>,
    },
    Symbol {
        query: String,
        reply: oneshot::Sender<Option<WorkspaceSymbolResponse>>,
    },
    SymbolResolve {
        symbol: WorkspaceSymbol,
        reply: oneshot::Sender<WorkspaceSymbol>,
    },
    Hover {
        url: Url,
        line: usize,
        column: usize,
        reply: oneshot::Sender<Option<Hover>>,
    },
    References {
        url: Url,
        line: usize,
        column: usize,
        include_declaration: bool,
        reply: oneshot::Sender<Vec<Location>>,
    },
    SemanticTokens {
        url: Url,
        reply: oneshot::Sender<Option<SemanticTokensResult>>,
    },
    SemanticTokensRange {
        url: Url,
        range: Range,
        reply: oneshot::Sender<Option<SemanticTokensRangeResult>>,
    },
    Formatting {
        url: Url,
        reply: oneshot::Sender<Option<Vec<TextEdit>>>,
    },
    RangeFormatting {
        url: Url,
        range: Range,
        reply: oneshot::Sender<Option<Vec<TextEdit>>>,
    },
    PrepareRename {
        url: Url,
        line: usize,
        column: usize,
        reply: oneshot::Sender<Option<PrepareRenameResponse>>,
    },
    Rename {
        url: Url,
        line: usize,
        column: usize,
        new_name: String,
        reply: oneshot::Sender<Result<Option<WorkspaceEdit>, String>>,
    },
    CodeAction {
        url: Url,
        range: Range,
        diagnostics: Vec<Diagnostic>,
        reply: oneshot::Sender<Option<CodeActionResponse>>,
    },
    SignatureHelp {
        url: Url,
        position: Position,
        reply: oneshot::Sender<Option<SignatureHelp>>,
    },
    FoldingRange {
        url: Url,
        reply: oneshot::Sender<Option<Vec<FoldingRange>>>,
    },
    SelectionRange {
        url: Url,
        positions: Vec<Position>,
        reply: oneshot::Sender<Option<Vec<SelectionRange>>>,
    },
    DocumentLink {
        url: Url,
        reply: oneshot::Sender<Option<Vec<DocumentLink>>>,
    },
    InlayHint {
        url: Url,
        range: Range,
        reply: oneshot::Sender<Option<Vec<InlayHint>>>,
    },
    InlayHintResolve {
        hint: InlayHint,
        reply: oneshot::Sender<InlayHint>,
    },
    PrepareCallHierarchy {
        url: Url,
        line: usize,
        column: usize,
        reply: oneshot::Sender<Option<Vec<CallHierarchyItem>>>,
    },
    IncomingCalls {
        item: CallHierarchyItem,
        reply: oneshot::Sender<Option<Vec<CallHierarchyIncomingCall>>>,
    },
    OutgoingCalls {
        item: CallHierarchyItem,
        reply: oneshot::Sender<Option<Vec<CallHierarchyOutgoingCall>>>,
    },
    CodeLens {
        url: Url,
        reply: oneshot::Sender<Option<Vec<CodeLens>>>,
    },
    CodeLensResolve {
        lens: CodeLens,
        reply: oneshot::Sender<CodeLens>,
    },
}

pub struct BackgroundTask {
    metadata: Metadata,
    paths: Vec<PathSet>,
    total: usize,
    progress: bool,
}

pub enum ServerConfigItem {
    UseOperatorCompletion(bool),
}

#[derive(Default)]
pub struct ServerConfig {
    use_operator_completion: bool,
}

impl ServerConfig {
    pub fn set(&mut self, item: ServerConfigItem) {
        match item {
            ServerConfigItem::UseOperatorCompletion(x) => self.use_operator_completion = x,
        }
    }
}

struct ParsedDocument {
    parser: Parser,
    analyzer: Analyzer,
    ir_data: OnceCell<(EvaluatedInfo, IrInsights)>,
    pass1_errors: Vec<AnalyzerError>,
}

impl ParsedDocument {
    fn ir_data(&self, path: PathId) -> &(EvaluatedInfo, IrInsights) {
        self.ir_data.get_or_init(|| {
            // Another file changed since this buffer was analyzed. Reuse its syntax
            // and pass-one symbols without republishing diagnostics or references.
            let mut ir = veryl_analyzer::ir::Ir::default();
            self.analyzer
                .analyze_pass2(&self.parser.veryl, &mut Context::default(), Some(&mut ir));
            (
                EvaluatedInfo::capture(path, &ir),
                IrInsights::capture(path, &ir),
            )
        })
    }

    fn evaluated(&self, path: PathId) -> &EvaluatedInfo {
        &self.ir_data(path).0
    }

    fn insights(&self, path: PathId) -> &IrInsights {
        &self.ir_data(path).1
    }
}

pub struct Server {
    client: Client,
    runtime: tokio::runtime::Handle,
    rcv: Receiver<MsgToServer>,
    queued_msgs: VecDeque<MsgToServer>,
    document_map: DashMap<PathBuf, Rope>,
    document_versions: HashMap<PathBuf, i32>,
    parsed_documents: HashMap<PathBuf, ParsedDocument>,
    partial_asts: HashMap<PathBuf, Veryl>,
    last_valid_asts: HashMap<PathBuf, (Rope, Veryl)>,
    completion_snapshots: HashMap<PathBuf, CompletionSnapshot>,
    metadata_map: DashMap<PathBuf, Metadata>,
    cache_dir: PathBuf,
    lsp_token: i32,
    background_tasks: VecDeque<BackgroundTask>,
    loaded_projects: HashMap<PathBuf, Arc<Metadata>>,
    config: ServerConfig,
    capability: Capability,
    pending_diagnostics: BTreeMap<Url, i32>,
    dirty_open_diagnostics: BTreeSet<PathBuf>,
    post_pass1_errors: Vec<AnalyzerError>,
    pending_disk_updates: BTreeSet<Url>,
    reference_refresh_at: Option<Instant>,
    work_done_progress: bool,
    semantic_tokens_refresh: bool,
    document_inputs: BTreeMap<PathId, DocumentInputs>,
    references: ReferenceIndex,
    incremental: LsIncrementalMap,
}

struct DocumentInputs {
    project: StrId,
    imports: Vec<Import>,
    candidates: Vec<ReferenceCandidate>,
}

impl DocumentInputs {
    fn capture(project: &str, imports: PendingWatermark, candidates: usize) -> Self {
        Self {
            project: project.into(),
            imports: symbol_table::export_imports_since(imports),
            candidates: reference_table::export_candidates_since(candidates),
        }
    }
}

struct DiskSource {
    path: PathBuf,
    metadata: Arc<Metadata>,
    text: String,
}

#[derive(Default)]
struct ReferenceIndex {
    by_file: HashMap<PathId, Vec<(SymbolId, Token)>>,
    by_symbol: HashMap<SymbolId, Vec<Token>>,
}

impl Server {
    pub fn new(client: Client, rcv: Receiver<MsgToServer>) -> Self {
        Server {
            client,
            runtime: tokio::runtime::Handle::current(),
            rcv,
            queued_msgs: VecDeque::new(),
            document_map: DashMap::new(),
            document_versions: HashMap::new(),
            parsed_documents: HashMap::new(),
            partial_asts: HashMap::new(),
            last_valid_asts: HashMap::new(),
            completion_snapshots: HashMap::new(),
            metadata_map: DashMap::new(),
            cache_dir: veryl_path::cache_path(),
            lsp_token: 0,
            background_tasks: VecDeque::new(),
            loaded_projects: HashMap::new(),
            config: ServerConfig::default(),
            capability: Capability::default(),
            pending_diagnostics: BTreeMap::new(),
            dirty_open_diagnostics: BTreeSet::new(),
            post_pass1_errors: Vec::new(),
            pending_disk_updates: BTreeSet::new(),
            reference_refresh_at: None,
            work_done_progress: true,
            semantic_tokens_refresh: false,
            document_inputs: BTreeMap::new(),
            references: ReferenceIndex::default(),
            incremental: LsIncrementalMap::default(),
        }
    }

    pub fn serve(&mut self) {
        loop {
            let msg = if let Some(msg) = self.queued_msgs.pop_front() {
                Ok(msg)
            } else {
                match self.rcv.try_recv() {
                    Ok(msg) => Ok(msg),
                    Err(async_channel::TryRecvError::Closed) => break,
                    Err(async_channel::TryRecvError::Empty) => {
                        if !self.background_tasks.is_empty() {
                            self.run_background_step();
                            continue;
                        }
                        if let Some(deadline) = self.reference_refresh_at {
                            match self.runtime.block_on(async {
                                tokio::time::timeout_at(deadline.into(), self.rcv.recv()).await
                            }) {
                                Ok(msg) => msg,
                                Err(_) => {
                                    self.finish_reference_refresh();
                                    continue;
                                }
                            }
                        } else {
                            self.rcv.recv_blocking()
                        }
                    }
                }
            };
            let Ok(msg) = msg else {
                break;
            };
            match msg {
                MsgToServer::Initialize { capability } => {
                    self.work_done_progress = capability.work_done_progress;
                    self.semantic_tokens_refresh = capability.semantic_tokens_refresh;
                    self.capability = capability;
                }
                MsgToServer::DidOpen { url, text, version } => self.did_open(&url, &text, version),
                MsgToServer::DidChange {
                    url,
                    changes,
                    version,
                } => self.did_change(url, changes, version),
                MsgToServer::DidClose { url } => self.did_close(&url),
                MsgToServer::DiskSourcesChanged(urls) => self.update_disk_sources(urls),
                MsgToServer::DidChangeWorkspaceFolders { added, removed } => {
                    self.did_change_workspace_folders(&added, &removed)
                }
                MsgToServer::DidChangeConfiguration(x) => self.config.set(x),
                MsgToServer::WillDeleteFile { url } => self.on_remove(url),
                MsgToServer::Completion {
                    url,
                    line,
                    column,
                    context,
                    reply,
                } => {
                    let res = self.completion(&url, line, column, &context);
                    let _ = reply.send(res);
                }
                MsgToServer::CompletionResolve { item, reply } => {
                    let _ = reply.send(resolve_completion_item(*item));
                }
                MsgToServer::GotoDeclaration {
                    url,
                    line,
                    column,
                    reply,
                } => {
                    let res = self.goto_declaration(&url, line, column);
                    let _ = reply.send(res);
                }
                MsgToServer::GotoDefinition {
                    url,
                    line,
                    column,
                    reply,
                } => {
                    let res = self.goto_definition(&url, line, column);
                    let _ = reply.send(res);
                }
                MsgToServer::GotoTypeDefinition {
                    url,
                    line,
                    column,
                    reply,
                } => {
                    let res = self.goto_type_definition(&url, line, column);
                    let _ = reply.send(res);
                }
                MsgToServer::GotoImplementation {
                    url,
                    line,
                    column,
                    reply,
                } => {
                    let res = self.goto_implementation(&url, line, column);
                    let _ = reply.send(res);
                }
                MsgToServer::DocumentSymbol { url, reply } => {
                    let res = self.document_symbol(&url);
                    let _ = reply.send(res);
                }
                MsgToServer::DocumentHighlight {
                    url,
                    line,
                    column,
                    reply,
                } => {
                    let res = self.document_highlight(&url, line, column);
                    let _ = reply.send(res);
                }
                MsgToServer::Symbol { query, reply } => {
                    let res = self.symbol(&query);
                    let _ = reply.send(res);
                }
                MsgToServer::SymbolResolve { symbol, reply } => {
                    let res = self.symbol_resolve(symbol);
                    let _ = reply.send(res);
                }
                MsgToServer::Hover {
                    url,
                    line,
                    column,
                    reply,
                } => {
                    let res = self.hover(&url, line, column);
                    let _ = reply.send(res);
                }
                MsgToServer::References {
                    url,
                    line,
                    column,
                    include_declaration,
                    reply,
                } => {
                    let res = self.references(&url, line, column, include_declaration);
                    let _ = reply.send(res);
                }
                MsgToServer::SemanticTokens { url, reply } => {
                    let res = self.semantic_tokens(&url);
                    let _ = reply.send(res);
                }
                MsgToServer::SemanticTokensRange { url, range, reply } => {
                    let res = self.semantic_tokens_range(&url, range);
                    let _ = reply.send(res);
                }
                MsgToServer::Formatting { url, reply } => {
                    let res = self.formatting(&url);
                    let _ = reply.send(res);
                }
                MsgToServer::RangeFormatting { url, range, reply } => {
                    let res = self.range_formatting(&url, range);
                    let _ = reply.send(res);
                }
                MsgToServer::PrepareRename {
                    url,
                    line,
                    column,
                    reply,
                } => {
                    let res = self.prepare_rename(&url, line, column);
                    let _ = reply.send(res);
                }
                MsgToServer::Rename {
                    url,
                    line,
                    column,
                    new_name,
                    reply,
                } => {
                    let res = self.rename(&url, line, column, &new_name);
                    let _ = reply.send(res);
                }
                MsgToServer::CodeAction {
                    url,
                    range,
                    diagnostics,
                    reply,
                } => {
                    let res = self.code_action(&url, range, &diagnostics);
                    let _ = reply.send(res);
                }
                MsgToServer::SignatureHelp {
                    url,
                    position,
                    reply,
                } => {
                    let res = self.signature_help(&url, position);
                    let _ = reply.send(res);
                }
                MsgToServer::FoldingRange { url, reply } => {
                    let res = self.folding_range(&url);
                    let _ = reply.send(res);
                }
                MsgToServer::SelectionRange {
                    url,
                    positions,
                    reply,
                } => {
                    let res = self.selection_range(&url, &positions);
                    let _ = reply.send(res);
                }
                MsgToServer::DocumentLink { url, reply } => {
                    let res = self.document_link(&url);
                    let _ = reply.send(res);
                }
                MsgToServer::InlayHint { url, range, reply } => {
                    let res = self.inlay_hint(&url, range);
                    let _ = reply.send(res);
                }
                MsgToServer::InlayHintResolve { hint, reply } => {
                    let _ = reply.send(resolve_inlay_hint(hint));
                }
                MsgToServer::PrepareCallHierarchy {
                    url,
                    line,
                    column,
                    reply,
                } => {
                    let res = self.prepare_call_hierarchy(&url, line, column);
                    let _ = reply.send(res);
                }
                MsgToServer::IncomingCalls { item, reply } => {
                    let res = self.incoming_calls(&item);
                    let _ = reply.send(res);
                }
                MsgToServer::OutgoingCalls { item, reply } => {
                    let res = self.outgoing_calls(&item);
                    let _ = reply.send(res);
                }
                MsgToServer::CodeLens { url, reply } => {
                    let res = self.code_lens(&url);
                    let _ = reply.send(res);
                }
                MsgToServer::CodeLensResolve { lens, reply } => {
                    let res = self.code_lens_resolve(lens);
                    let _ = reply.send(res);
                }
            }
        }
    }

    fn run_background_step(&mut self) {
        let mut task = self.background_tasks.pop_front().unwrap();
        if !task.progress {
            self.progress_start("background analyze");
            task.progress = true;
        }
        if let Some(path) = task.paths.pop() {
            self.background_analyze(&path, &task.metadata);
            let pcnt = (task.total - task.paths.len()) * 100 / task.total;
            self.progress_report(
                &format!("{}", path.src.file_name().unwrap().to_string_lossy()),
                pcnt as u32,
            );
        }
        if !task.paths.is_empty() {
            self.background_tasks.push_front(task);
            return;
        }

        self.refresh_project_symbols();
        let metadata = Arc::new(task.metadata);
        self.loaded_projects
            .insert(metadata.metadata_path.clone(), Arc::clone(&metadata));
        if self.background_tasks.is_empty() {
            let urls = std::mem::take(&mut self.pending_disk_updates);
            if self.reload_closed_files(urls) {
                self.refresh_project_symbols();
            }
            for (url, version) in std::mem::take(&mut self.pending_diagnostics) {
                let text = url.to_file_path().and_then(|path| {
                    self.document_map
                        .get(path.as_ref())
                        .map(|rope| rope.to_string())
                });
                if let Some(text) = text {
                    self.on_change(&url, &text, version);
                }
            }
        }
        if let Some(inc) = self.incremental.get(&metadata) {
            inc.save();
        }
        self.progress_done("background analyze done");
        if self.background_tasks.is_empty() {
            self.finish_reference_refresh();
        }
    }
}

impl Server {
    fn did_open(&mut self, url: &Url, text: &str, version: i32) {
        if let Ok(metadata) = self.get_metadata(url)
            && !self.loaded_projects.contains_key(&metadata.metadata_path)
            && !self
                .background_tasks
                .iter()
                .any(|task| task.metadata.metadata_path == metadata.metadata_path)
            && url
                .to_file_path()
                .is_some_and(|path| !path.starts_with(&self.cache_dir))
        {
            self.queue_background_analysis(metadata, url);
        }
        self.on_change(url, text, version);
    }

    fn did_change(
        &mut self,
        url: Url,
        mut changes: Vec<TextDocumentContentChangeEvent>,
        mut version: i32,
    ) {
        while let Ok(msg) = self.rcv.try_recv() {
            self.queued_msgs.push_back(msg);
        }
        let Some(path) = url.to_file_path().map(|p| p.into_owned()) else {
            return;
        };
        let mut rope = self
            .document_map
            .get(&path)
            .map(|r| r.clone())
            .unwrap_or_default();
        apply_content_changes(&mut rope, &changes);
        while matches!(
            self.queued_msgs.front(),
            Some(MsgToServer::DidChange { url: next_url, .. }) if *next_url == url
        ) {
            if let Some(MsgToServer::DidChange {
                changes: next_changes,
                version: next_version,
                ..
            }) = self.queued_msgs.pop_front()
            {
                changes = next_changes;
                version = next_version;
                apply_content_changes(&mut rope, &changes);
            }
        }
        let text = rope.to_string();
        self.on_change(&url, &text, version);
    }

    fn did_close(&mut self, url: &Url) {
        let Some(path) = url.to_file_path() else {
            return;
        };
        if self.document_map.remove(path.as_ref()).is_none() {
            return;
        }
        self.document_versions.remove(path.as_ref());
        self.parsed_documents.remove(path.as_ref());
        self.partial_asts.remove(path.as_ref());
        self.last_valid_asts.remove(path.as_ref());
        self.completion_snapshots.remove(path.as_ref());
        let path = path.into_owned();
        self.dirty_open_diagnostics.remove(&path);
        self.pending_diagnostics.remove(url);
        if !self.background_tasks.is_empty() {
            self.drop_closed_file(&path);
            self.pending_disk_updates.insert(url.clone());
            return;
        }
        if self.reload_closed_files([url.clone()]) || self.drop_closed_file(&path) {
            self.update_project_after_disk_change();
        }
    }

    fn update_disk_sources(&mut self, urls: impl IntoIterator<Item = Url>) {
        let mut manifest_urls = Vec::new();
        let mut source_urls = Vec::new();
        for url in urls {
            let is_manifest = url
                .to_file_path()
                .and_then(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| matches!(n, "Veryl.toml" | "Veryl.lock"))
                })
                .unwrap_or(false);
            if is_manifest {
                manifest_urls.push(url);
            } else {
                source_urls.push(url);
            }
        }
        if !manifest_urls.is_empty() {
            self.reload_manifests(manifest_urls);
        }
        if source_urls.is_empty() {
            return;
        }
        if !self.background_tasks.is_empty() {
            self.pending_disk_updates.extend(source_urls);
            return;
        }
        if self.reload_closed_files(source_urls) {
            self.update_project_after_disk_change();
        }
    }

    fn did_change_workspace_folders(
        &mut self,
        _added: &[WorkspaceFolder],
        removed: &[WorkspaceFolder],
    ) {
        for folder in removed {
            if let Some(folder_path) = folder.uri.to_file_path() {
                let folder_path = folder_path.into_owned();
                self.metadata_map
                    .retain(|path, _| !path.starts_with(&folder_path));
                let manifests: Vec<_> = self
                    .loaded_projects
                    .keys()
                    .filter(|manifest| manifest.starts_with(&folder_path))
                    .cloned()
                    .collect();
                for manifest in manifests {
                    self.invalidate_project_by_manifest(&manifest);
                }
            }
        }
    }

    fn reload_manifests(&mut self, urls: Vec<Url>) {
        let mut affected_manifests = BTreeSet::new();
        for url in urls {
            let Some(path) = url.to_file_path() else {
                continue;
            };
            let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            for (manifest_path, meta) in &self.loaded_projects {
                let lock_canonical = meta
                    .lockfile_path
                    .canonicalize()
                    .unwrap_or_else(|_| meta.lockfile_path.clone());
                if *manifest_path == canonical
                    || meta.metadata_path == path.as_ref()
                    || lock_canonical == canonical
                    || meta.lockfile_path == path.as_ref()
                {
                    affected_manifests.insert(manifest_path.clone());
                }
            }
        }
        for manifest_path in affected_manifests {
            self.invalidate_project_by_manifest(&manifest_path);
            let Ok(metadata) = Metadata::load(&manifest_path) else {
                continue;
            };
            let open_docs: Vec<(PathBuf, Url, i32)> = self
                .document_map
                .iter()
                .filter_map(|entry| {
                    let path = entry.key().clone();
                    let matches = Metadata::search_from(&path)
                        .ok()
                        .and_then(|m| m.canonicalize().ok())
                        .is_some_and(|m| m == manifest_path);
                    if matches {
                        let url = Url::from_file_path(&path)?;
                        let version = *self.document_versions.get(&path).unwrap_or(&0);
                        Some((path, url, version))
                    } else {
                        None
                    }
                })
                .collect();
            if let Some((_, first_url, _)) = open_docs.first() {
                self.queue_background_analysis(metadata, first_url);
                for (_, url, version) in open_docs {
                    self.pending_diagnostics.insert(url, version);
                }
            }
        }
    }

    fn invalidate_project_by_manifest(&mut self, manifest_path: &PathBuf) {
        self.metadata_map
            .retain(|_, meta| meta.metadata_path != *manifest_path);
        if let Some(meta) = self.loaded_projects.remove(manifest_path) {
            let prj = meta.project.name.as_str();
            let paths: Vec<PathId> = self
                .document_inputs
                .keys()
                .copied()
                .filter(|id| {
                    resource_table::get_path_value(*id).is_some_and(|p| {
                        Metadata::search_from(&p)
                            .ok()
                            .and_then(|m| m.canonicalize().ok())
                            .is_some_and(|m| m == *manifest_path)
                    })
                })
                .collect();
            for id in paths {
                self.drop_document(id, Some(prj));
            }
            self.background_tasks
                .retain(|task| task.metadata.metadata_path != *manifest_path);
        }
    }

    fn reload_closed_files(&mut self, urls: impl IntoIterator<Item = Url>) -> bool {
        let urls: BTreeSet<_> = urls.into_iter().collect();
        let mut sources = Vec::new();
        let mut changed = false;
        // Drop the previous declarations for all changed paths before registering
        // replacements. A rename can move declarations between those paths.
        for url in urls {
            changed |= self.prepare_closed_file(&url, &mut sources);
        }
        for DiskSource {
            path,
            metadata,
            text,
        } in sources
        {
            self.analyze_disk_source(&path, &metadata.project.name, &metadata, &text);
        }
        changed
    }

    fn prepare_closed_file(&mut self, url: &Url, sources: &mut Vec<DiskSource>) -> bool {
        let Some(path) = url.to_file_path() else {
            return false;
        };
        if path.extension().is_none_or(|ext| ext != "veryl")
            || path.starts_with(&self.cache_dir)
            || self.document_map.contains_key(path.as_ref())
        {
            return false;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => {
                return self.drop_closed_file(&path.into_owned());
            }
            Err(_) => return false,
        };
        let Ok(manifest) = Metadata::search_from(&path) else {
            return false;
        };
        let Ok(canonical_manifest) = manifest.canonicalize() else {
            return false;
        };
        let Some(metadata) = self.loaded_projects.get(&canonical_manifest).cloned() else {
            return false;
        };
        let project_root = metadata.project_path();
        let editor_root = manifest.parent().unwrap();
        let source_path = if editor_root
            .canonicalize()
            .is_ok_and(|root| root == project_root)
            && let Ok(relative) = path.strip_prefix(editor_root)
        {
            project_root.join(relative)
        } else {
            path.to_path_buf()
        };
        if !metadata.contains_source_path(&source_path) {
            return false;
        }
        let path = path.into_owned();
        let project = &metadata.project.name;
        if let Some(id) = resource_table::get_path_id(&path) {
            self.drop_document(id, Some(project));
        }
        sources.push(DiskSource {
            path,
            metadata,
            text,
        });
        true
    }

    fn drop_closed_file(&mut self, path: &PathBuf) -> bool {
        if let Some(id) = resource_table::get_path_id(path)
            && self.document_inputs.contains_key(&id)
        {
            self.drop_document(id, None);
            true
        } else {
            false
        }
    }

    fn queue_background_analysis(&mut self, mut metadata: Metadata, url: &Url) {
        let manifest = url
            .to_file_path()
            .and_then(|path| Metadata::search_from(path).ok());
        if let (Some(manifest), Ok(mut paths)) = (manifest, metadata.paths::<&str>(&[], true, true))
        {
            let editor_root = manifest.parent().unwrap();
            let project_root = metadata.project_path();
            // Use the editor's path spelling for both disk sources and open buffers.
            if editor_root
                .canonicalize()
                .is_ok_and(|root| root == project_root)
            {
                for path in &mut paths {
                    if path.prj == metadata.project.name
                        && let Ok(relative) = path.src.strip_prefix(&project_root)
                    {
                        path.src = editor_root.join(relative);
                    }
                }
            }
            self.background_tasks.push_back(BackgroundTask {
                total: paths.len(),
                metadata,
                paths,
                progress: false,
            });
        }
    }

    fn get_line(&self, url: &Url, line: usize) -> Option<String> {
        if let Some(path) = url.to_file_path()
            && let Some(rope) = self.document_map.get(path.as_ref())
            && let Some(slice) = rope.get_line(line - 1)
        {
            return Some(slice.to_string());
        }
        None
    }

    fn source_column(&self, url: &Url, line: usize, column: usize) -> usize {
        url.to_file_path()
            .and_then(|path| {
                self.document_map
                    .get(path.as_ref())
                    .map(|text| parser_column(&text, line - 1, column - 1))
            })
            .unwrap_or(column)
    }

    fn completion(
        &mut self,
        url: &Url,
        line: usize,
        column: usize,
        context: &Option<CompletionContext>,
    ) -> Option<CompletionResponse> {
        let source_column = self.source_column(url, line, column);
        let line_text = self.get_line(url, line);
        let before_cursor = line_text.as_deref().map(|text| {
            text.chars()
                .take(source_column.saturating_sub(1))
                .collect::<String>()
        });
        let path = url.to_file_path();
        let snapshot = path
            .as_deref()
            .and_then(|p| self.completion_snapshots.get(p));
        let container = current_namespace(url, line, source_column);
        let lexical = self.completion_namespace(url, line, source_column);
        let snapshot_ns = if lexical.is_none() && container.is_none() {
            snapshot.and_then(|s| {
                let rope = self.document_map.get(path.as_deref()?)?;
                s.namespace_at(&rope, line, source_column)
            })
        } else {
            None
        };
        let active_ns = lexical
            .as_ref()
            .or(container.as_ref())
            .or(snapshot_ns.as_ref());

        match context.as_ref().map(|x| x.trigger_kind) {
            Some(CompletionTriggerKind::TRIGGER_CHARACTER) => {
                let trigger = context
                    .as_ref()
                    .and_then(|x| x.trigger_character.as_deref());
                match trigger {
                    Some(".") => {
                        let before_dot = before_cursor.as_deref()?.strip_suffix('.')?;
                        let segments = extract_dot_receiver_chain(before_dot);
                        let items = resolve_member_chain(&segments, active_ns)
                            .map(|sym| get_member(&sym))
                            .or_else(|| {
                                let path = path.as_deref()?;
                                if self.parsed_documents.contains_key(path) {
                                    return None;
                                }
                                let text = self.document_map.get(path)?;
                                snapshot?.member_items(&segments, &text, line, source_column)
                            })
                            .unwrap_or_default();
                        Some(CompletionResponse::Array(items))
                    }
                    Some(":") => {
                        let segments = extract_scoped_prefix(before_cursor.as_deref()?)?;
                        let mut items = completion_scoped(&segments, active_ns);
                        if items.is_empty()
                            && let Some(snap) = snapshot
                        {
                            items = snap.scoped_items(&segments);
                        }
                        Some(CompletionResponse::Array(items))
                    }
                    Some(trigger) if self.config.use_operator_completion => {
                        completion_operator(line, column, trigger)
                    }
                    _ => None,
                }
            }
            None
            | Some(
                CompletionTriggerKind::INVOKED
                | CompletionTriggerKind::TRIGGER_FOR_INCOMPLETE_COMPLETIONS,
            ) => {
                let mut items = if let Some(ref before) = before_cursor
                    && let Some(scoped_before) = before
                        .rfind("::")
                        .filter(|&pos| {
                            before[pos + 2..]
                                .chars()
                                .all(|c| c.is_alphanumeric() || c == '_')
                        })
                        .map(|pos| &before[..pos + 2])
                    && let Some(segments) = extract_scoped_prefix(scoped_before)
                {
                    let mut scoped = completion_scoped(&segments, active_ns);
                    if scoped.is_empty()
                        && let Some(snap) = snapshot
                    {
                        scoped = snap.scoped_items(&segments);
                    }
                    scoped
                } else {
                    let site = before_cursor
                        .as_deref()
                        .map(detect_completion_site)
                        .unwrap_or(CompletionSite::General);
                    let mut items = if let Ok(metadata) = self.get_metadata(url) {
                        completion_symbol(
                            &metadata,
                            container.as_ref(),
                            lexical.as_ref(),
                            site,
                            self.capability.completion_snippet_support,
                            self.capability.completion_resolve_support,
                        )
                    } else {
                        vec![]
                    };
                    if let Some(path) = url.to_file_path()
                        && !self.parsed_documents.contains_key(path.as_ref())
                        && let Some(snapshot) = self.completion_snapshots.get(path.as_ref())
                        && let Some(text) = self.document_map.get(path.as_ref())
                    {
                        items.extend(snapshot.items(&text, line, source_column));
                    }
                    items.append(&mut completion_keyword(site));
                    items
                };
                if let Some(text) = line_text.as_deref() {
                    set_completion_edit_ranges(&mut items, text, line, source_column);
                }
                Some(CompletionResponse::Array(items))
            }
            _ => None,
        }
    }

    fn completion_namespace(&self, url: &Url, line: usize, column: usize) -> Option<Namespace> {
        let path = url.to_file_path()?;
        let document = self.parsed_documents.get(path.as_ref())?;
        let mut finder = Finder::new();
        finder.line = line as u32;
        finder.column = column.saturating_sub(1).max(1) as u32;
        finder.veryl(&document.parser.veryl);
        let (scope, context) = scope::token_scope(finder.token?.id)?;
        Some(scope::namespace(scope, &context))
    }

    fn find_at(&self, url: &Url, line: usize, column: usize) -> Option<Finder> {
        let path = url.to_file_path()?;
        let document = self.parsed_documents.get(path.as_ref())?;
        let mut finder = Finder::new();
        finder.line = line as u32;
        finder.column = self.source_column(url, line, column) as u32;
        finder.veryl(&document.parser.veryl);
        Some(finder)
    }

    fn symbol_at(&self, url: &Url, line: usize, column: usize) -> Option<Rc<Symbol>> {
        let path = url.to_file_path()?;
        let finder = self.find_at(url, line, column)?;
        let references =
            resource_table::get_path_id(path.to_path_buf()).and_then(|id| self.file_references(id));
        symbol_at_finder(&finder, references.as_deref())
    }

    fn goto_response_for_symbols(
        &self,
        url: &Url,
        line: usize,
        column: usize,
        symbols: &[Rc<Symbol>],
        link_support: bool,
    ) -> Option<GotoDefinitionResponse> {
        let mut sources = HashMap::new();
        let origin_selection_range = if link_support {
            self.find_at(url, line, column).and_then(|finder| {
                let token = finder.token?;
                let path = url.to_file_path()?;
                let rope = self.document_map.get(path.as_ref())?;
                Some(byte_range(&rope, token.pos as usize, token.length as usize))
            })
        } else {
            None
        };

        let mut locs = Vec::new();
        let mut links = Vec::new();
        for symbol in symbols {
            let Some(target_loc) = to_location(&symbol.token, &mut sources) else {
                continue;
            };
            if link_support {
                let target_range = symbol_full_range(symbol)
                    .and_then(|r| to_token_range(&r, &mut sources))
                    .unwrap_or(target_loc.range);
                links.push(LocationLink {
                    origin_selection_range,
                    target_uri: target_loc.uri,
                    target_range,
                    target_selection_range: target_loc.range,
                });
            } else {
                locs.push(target_loc);
            }
        }
        if link_support {
            (!links.is_empty()).then_some(GotoDefinitionResponse::Link(links))
        } else if locs.len() == 1 {
            Some(GotoDefinitionResponse::Scalar(locs.remove(0)))
        } else {
            (!locs.is_empty()).then_some(GotoDefinitionResponse::Array(locs))
        }
    }

    fn goto_declaration(
        &mut self,
        url: &Url,
        line: usize,
        column: usize,
    ) -> Option<GotoDeclarationResponse> {
        let symbol = self.symbol_at(url, line, column)?;
        let decl = resolve_declaration_symbol(&symbol)?;
        self.goto_response_for_symbols(
            url,
            line,
            column,
            &[decl],
            self.capability.declaration_link_support,
        )
    }

    fn goto_definition(
        &mut self,
        url: &Url,
        line: usize,
        column: usize,
    ) -> Option<GotoDefinitionResponse> {
        if let Some(symbol) = self.symbol_at(url, line, column) {
            if matches!(symbol.kind, VerylSymbolKind::SystemVerilog)
                && let Ok(metadata) = self.get_metadata(url)
                && let Some(loc) = resolve_sv_definition(&symbol, &metadata)
            {
                if self.capability.definition_link_support {
                    let origin = self.find_at(url, line, column).and_then(|f| {
                        let tok = f.token?;
                        let mut sources = HashMap::new();
                        to_location(&tok, &mut sources).map(|l| l.range)
                    });
                    return Some(GotoDefinitionResponse::Link(vec![LocationLink {
                        origin_selection_range: origin,
                        target_uri: loc.uri,
                        target_range: loc.range,
                        target_selection_range: loc.range,
                    }]));
                }
                return Some(GotoDefinitionResponse::Scalar(loc));
            }
            return self.goto_response_for_symbols(
                url,
                line,
                column,
                &[symbol],
                self.capability.definition_link_support,
            );
        }

        let path = url.to_file_path()?;
        let rope = self.document_map.get(path.as_ref())?;
        let veryl = self
            .parsed_documents
            .get(path.as_ref())
            .map(|d| &d.parser.veryl)
            .or_else(|| self.partial_asts.get(path.as_ref()))
            .or_else(|| self.last_valid_asts.get(path.as_ref()).map(|(_, v)| v))?;
        let pos = Position::new(
            line.saturating_sub(1) as u32,
            column.saturating_sub(1) as u32,
        );
        let loc = resolve_include_target(veryl, path.as_ref(), &rope, pos)?;
        Some(GotoDefinitionResponse::Scalar(loc))
    }

    fn goto_type_definition(
        &mut self,
        url: &Url,
        line: usize,
        column: usize,
    ) -> Option<GotoTypeDefinitionResponse> {
        let symbol = self.symbol_at(url, line, column)?;
        let targets = resolve_type_definition_symbols(&symbol);
        self.goto_response_for_symbols(
            url,
            line,
            column,
            &targets,
            self.capability.type_definition_link_support,
        )
    }

    fn goto_implementation(
        &mut self,
        url: &Url,
        line: usize,
        column: usize,
    ) -> Option<GotoImplementationResponse> {
        let symbol = self.symbol_at(url, line, column)?;
        let targets = resolve_implementation_symbols(&symbol);
        self.goto_response_for_symbols(
            url,
            line,
            column,
            &targets,
            self.capability.implementation_link_support,
        )
    }

    fn document_symbol(&mut self, url: &Url) -> Option<DocumentSymbolResponse> {
        let path = url.to_file_path()?;
        if let Some(doc) = self.parsed_documents.get(path.as_ref()) {
            let rope = self.document_map.get(path.as_ref())?;
            return Some(document_symbols(
                &rope,
                &doc.parser.veryl,
                self.capability.hierarchical_document_symbol,
                url,
            ));
        }
        if let Some(veryl) = self.partial_asts.get(path.as_ref()) {
            let rope = self.document_map.get(path.as_ref())?;
            return Some(document_symbols(
                &rope,
                veryl,
                self.capability.hierarchical_document_symbol,
                url,
            ));
        }
        let (rope, veryl) = self.last_valid_asts.get(path.as_ref())?;
        Some(document_symbols(
            rope,
            veryl,
            self.capability.hierarchical_document_symbol,
            url,
        ))
    }

    fn document_highlight(
        &mut self,
        url: &Url,
        line: usize,
        column: usize,
    ) -> Option<Vec<DocumentHighlight>> {
        if self.background_tasks.is_empty() && self.reference_refresh_at.is_some() {
            self.finish_reference_refresh();
        }
        let path = url.to_file_path()?;
        let path_id = resource_table::get_path_id(path.to_path_buf())?;
        let symbol = self.symbol_at(url, line, column)?;
        let rope = self.document_map.get(path.as_ref())?;
        let doc = self.parsed_documents.get(path.as_ref())?;
        let references = self.references.by_symbol.get(&symbol.id).map(Vec::as_slice);
        Some(document_highlights(
            &rope,
            path_id,
            &doc.parser.veryl,
            &symbol,
            references,
        ))
    }

    fn symbol(&mut self, query: &str) -> Option<WorkspaceSymbolResponse> {
        let mut sources = HashMap::new();
        let mut scored: Vec<(i32, Rc<Symbol>, SymbolKind, Option<String>)> = Vec::new();
        let query_lower = query.to_ascii_lowercase();

        for symbol in symbol_table::get_filtered(|_| true) {
            if matches!(
                symbol.kind,
                VerylSymbolKind::EnumMemberMangled
                    | VerylSymbolKind::PropNamespace
                    | VerylSymbolKind::GenericInstance(_)
            ) {
                continue;
            }
            let name = symbol.token.text.to_string();
            if is_anonymous_text(symbol.token.text) {
                continue;
            }
            let Some(score) = score_symbol_match(&name, &query_lower) else {
                continue;
            };
            let kind = lsp_symbol_kind(&symbol.kind);
            let container =
                (!symbol.namespace.paths.is_empty()).then(|| symbol.namespace.to_string());
            scored.push((score, symbol, kind, container));
        }

        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.token.text.to_string().cmp(&b.1.token.text.to_string()))
        });

        if self.capability.workspace_symbol_resolve_support {
            let nested = scored
                .into_iter()
                .filter_map(|(_, symbol, kind, container_name)| {
                    let uri = Url::from_file_path(symbol.token.source.to_string())?;
                    Some(WorkspaceSymbol {
                        name: symbol.token.text.to_string(),
                        kind,
                        tags: None,
                        container_name,
                        location: OneOf::Right(WorkspaceLocation { uri }),
                        data: Some(json!({ "symbolId": symbol.id.0 })),
                    })
                })
                .collect();
            Some(WorkspaceSymbolResponse::Nested(nested))
        } else {
            let flat = scored
                .into_iter()
                .filter_map(|(_, symbol, kind, container_name)| {
                    let location = to_location(&symbol.token, &mut sources)?;
                    #[allow(deprecated)]
                    Some(SymbolInformation {
                        name: symbol.token.text.to_string(),
                        kind,
                        tags: None,
                        deprecated: None,
                        location,
                        container_name,
                    })
                })
                .collect();
            Some(WorkspaceSymbolResponse::Flat(flat))
        }
    }

    fn symbol_resolve(&self, mut symbol: WorkspaceSymbol) -> WorkspaceSymbol {
        if matches!(symbol.location, OneOf::Left(_)) {
            return symbol;
        }
        if let Some(id) = symbol
            .data
            .as_ref()
            .and_then(|d| d.get("symbolId"))
            .and_then(|v| v.as_u64())
            && let Some(sym) = symbol_table::get_rc(SymbolId(id as usize))
            && let Some(location) = to_location(&sym.token, &mut HashMap::new())
        {
            symbol.location = OneOf::Left(location);
        }
        symbol
    }

    fn hover(&mut self, url: &Url, line: usize, column: usize) -> Option<Hover> {
        url.to_file_path().and_then(|path| {
            let rope = self.document_map.get(path.as_ref())?;
            let document = self.parsed_documents.get(path.as_ref())?;
            let source_col = parser_column(&rope, line - 1, column - 1);
            let path_id = resource_table::get_path_id(path.to_path_buf());
            let references = path_id.and_then(|id| self.file_references(id));
            hover_at(
                path_id,
                &rope,
                &document.parser,
                line,
                source_col,
                references.as_deref(),
                |id| {
                    let source = if Some(id) == path_id {
                        document
                    } else {
                        self.parsed_documents
                            .get(&resource_table::get_path_value(id)?)?
                    };
                    Some(source.evaluated(id))
                },
            )
        })
    }

    fn references(
        &mut self,
        url: &Url,
        line: usize,
        column: usize,
        include_declaration: bool,
    ) -> Vec<Location> {
        if self.background_tasks.is_empty() && self.reference_refresh_at.is_some() {
            self.finish_reference_refresh();
        }
        let mut sources = HashMap::new();
        let mut locations = Vec::new();
        if let Some(symbol) = self.symbol_at(url, line, column) {
            let decl_loc = to_location(&symbol.token, &mut sources);
            if let Some(references) = self.references.by_symbol.get(&symbol.id) {
                for token in references {
                    if let Some(loc) = to_location(token, &mut sources)
                        && (include_declaration || decl_loc.as_ref() != Some(&loc))
                    {
                        locations.push(loc);
                    }
                }
            }
            if include_declaration
                && let Some(decl_loc) = decl_loc
                && !locations.contains(&decl_loc)
            {
                locations.insert(0, decl_loc);
            }
        }
        locations
    }

    fn semantic_tokens(&mut self, url: &Url) -> Option<SemanticTokensResult> {
        url.to_file_path().and_then(|path| {
            let id = resource_table::get_path_id(path.to_path_buf())?;
            let references = self.file_references(id);
            let veryl = self
                .parsed_documents
                .get(path.as_ref())
                .map(|doc| &doc.parser.veryl)
                .or_else(|| self.partial_asts.get(path.as_ref()));
            Some(SemanticTokensResult::Tokens(SemanticTokens {
                result_id: None,
                data: collect_semantic_tokens(id, references.as_deref(), veryl),
            }))
        })
    }

    fn semantic_tokens_range(
        &mut self,
        url: &Url,
        range: Range,
    ) -> Option<SemanticTokensRangeResult> {
        url.to_file_path().and_then(|path| {
            let id = resource_table::get_path_id(path.to_path_buf())?;
            let references = self.file_references(id);
            let veryl = self
                .parsed_documents
                .get(path.as_ref())
                .map(|doc| &doc.parser.veryl)
                .or_else(|| self.partial_asts.get(path.as_ref()));
            Some(SemanticTokensRangeResult::Tokens(SemanticTokens {
                result_id: None,
                data: collect_semantic_tokens_range(id, references.as_deref(), veryl, range),
            }))
        })
    }

    fn file_references(&self, path: PathId) -> Option<Cow<'_, [(SymbolId, Token)]>> {
        if self.reference_refresh_at.is_some() || !self.background_tasks.is_empty() {
            self.document_inputs.get(&path).map(|document| {
                Cow::Owned(reference_table::collect_references(
                    document.candidates.iter(),
                ))
            })
        } else {
            self.references
                .by_file
                .get(&path)
                .map(|references| Cow::Borrowed(references.as_slice()))
        }
    }

    fn refresh_semantic_tokens(&self) {
        if self.semantic_tokens_refresh {
            let client = self.client.clone();
            self.runtime.spawn(async move {
                let _ = client.semantic_tokens_refresh().await;
            });
        }
    }

    fn refresh_code_lens(&self) {
        if self.capability.code_lens_refresh {
            let client = self.client.clone();
            self.runtime.spawn(async move {
                let _ = client.code_lens_refresh().await;
            });
        }
    }

    fn refresh_inlay_hints(&self) {
        if self.capability.inlay_hint_refresh {
            let client = self.client.clone();
            self.runtime.spawn(async move {
                let _ = client.inlay_hint_refresh().await;
            });
        }
    }

    fn formatting(&mut self, url: &Url) -> Option<Vec<TextEdit>> {
        if let Some(path) = url.to_file_path()
            && let Ok(metadata) = self.get_metadata(url)
            && let Some(rope) = self.document_map.get(path.as_ref())
        {
            let line = rope.len_lines() as u32;
            if let Some(document) = self.parsed_documents.get(path.as_ref()) {
                let mut formatter = Formatter::new(&metadata);
                let raw_input: String = String::from(&*rope);
                formatter.format(&document.parser.veryl, &raw_input);

                let text_edit = TextEdit {
                    range: Range::new(Position::new(0, 0), Position::new(line, u32::MAX)),
                    new_text: formatter.as_str().to_string(),
                };

                return Some(vec![text_edit]);
            }
        }
        None
    }

    fn range_formatting(&mut self, url: &Url, range: Range) -> Option<Vec<TextEdit>> {
        let path = url.to_file_path()?;
        let metadata = self.get_metadata(url).ok()?;
        let rope = self.document_map.get(path.as_ref())?;
        let document = self.parsed_documents.get(path.as_ref())?;
        let mut formatter = Formatter::new(&metadata);
        let raw_input: String = String::from(&*rope);
        formatter.format(&document.parser.veryl, &raw_input);
        Some(range_formatting_edits(
            &raw_input,
            formatter.as_str(),
            range,
        ))
    }

    fn prepare_rename(
        &mut self,
        url: &Url,
        line: usize,
        column: usize,
    ) -> Option<PrepareRenameResponse> {
        if self.background_tasks.is_empty() && self.reference_refresh_at.is_some() {
            self.finish_reference_refresh();
        }
        let path = url.to_file_path()?;
        let finder = self.find_at(url, line, column)?;
        let token = finder.token?;
        let symbol = self.symbol_at(url, line, column)?;
        let rope = self.document_map.get(path.as_ref())?;
        prepare_rename_symbol(token, &rope, &symbol, &self.cache_dir)
    }

    fn rename(
        &mut self,
        url: &Url,
        line: usize,
        column: usize,
        new_name: &str,
    ) -> Result<Option<WorkspaceEdit>, String> {
        if !is_valid_veryl_identifier(new_name) {
            return Err(format!("invalid Veryl identifier: `{new_name}`"));
        }
        if self.background_tasks.is_empty() && self.reference_refresh_at.is_some() {
            self.finish_reference_refresh();
        }
        let Some(symbol) = self.symbol_at(url, line, column) else {
            return Ok(None);
        };
        let references = self.references.by_symbol.get(&symbol.id).map(Vec::as_slice);
        let mut extra_asts: HashMap<TokenSource, Veryl> = HashMap::new();
        if let Some(refs) = references {
            for tok in refs {
                if let TokenSource::File { path, .. } = tok.source
                    && let Some(path_buf) = resource_table::get_path_value(path)
                    && !self.parsed_documents.contains_key(&path_buf)
                    && !extra_asts.contains_key(&tok.source)
                    && let Ok(parsed) = Parser::parse(&tok.source.get_text(), &path_buf)
                {
                    extra_asts.insert(tok.source, parsed.veryl);
                }
            }
        }
        Ok(rename_symbol(
            &symbol,
            references,
            new_name,
            &self.cache_dir,
            |source| {
                let TokenSource::File { path, .. } = source else {
                    return None;
                };
                let path_buf = resource_table::get_path_value(*path)?;
                self.parsed_documents
                    .get(&path_buf)
                    .map(|doc| &doc.parser.veryl)
                    .or_else(|| extra_asts.get(source))
            },
        ))
    }

    fn code_action(
        &mut self,
        url: &Url,
        range: Range,
        diagnostics: &[Diagnostic],
    ) -> Option<CodeActionResponse> {
        if !self.capability.code_action_literal_support && diagnostics.is_empty() {
            // Still produce CodeAction items if requested; clients ignore unsupported fields.
        }
        let path = url.to_file_path()?;
        let rope = self.document_map.get(path.as_ref())?;
        let line = range.start.line as usize + 1;
        let column = parser_column(
            &rope,
            range.start.line as usize,
            range.start.character as usize,
        );
        let container = current_namespace(url, line, column);
        let lexical = self.completion_namespace(url, line, column);
        let active_ns = lexical.as_ref().or(container.as_ref());
        let veryl = self
            .parsed_documents
            .get(path.as_ref())
            .map(|d| &d.parser.veryl);
        let actions = code_actions(url, &rope, veryl, range, diagnostics, active_ns);
        Some(actions)
    }

    fn signature_help(&mut self, url: &Url, position: Position) -> Option<SignatureHelp> {
        let path = url.to_file_path()?;
        let rope = self.document_map.get(path.as_ref())?;
        let line = position.line as usize + 1;
        let col = parser_column(&rope, position.line as usize, position.character as usize);
        let container = current_namespace(url, line, col);
        let lexical = self.completion_namespace(url, line, col);
        let active_ns = lexical.as_ref().or(container.as_ref());
        signature_help(&rope, position, active_ns)
    }

    fn folding_range(&mut self, url: &Url) -> Option<Vec<FoldingRange>> {
        let path = url.to_file_path()?;
        let rope = self.document_map.get(path.as_ref())?;
        let veryl = self
            .parsed_documents
            .get(path.as_ref())
            .map(|d| &d.parser.veryl)
            .or_else(|| self.partial_asts.get(path.as_ref()))
            .or_else(|| self.last_valid_asts.get(path.as_ref()).map(|(_, v)| v));
        Some(folding_ranges(&rope, veryl))
    }

    fn selection_range(
        &mut self,
        url: &Url,
        positions: &[Position],
    ) -> Option<Vec<SelectionRange>> {
        let path = url.to_file_path()?;
        let rope = self.document_map.get(path.as_ref())?;
        let veryl = self
            .parsed_documents
            .get(path.as_ref())
            .map(|d| &d.parser.veryl)
            .or_else(|| self.partial_asts.get(path.as_ref()))
            .or_else(|| self.last_valid_asts.get(path.as_ref()).map(|(_, v)| v))?;
        Some(selection_ranges(&rope, veryl, positions))
    }

    fn document_link(&mut self, url: &Url) -> Option<Vec<DocumentLink>> {
        let path = url.to_file_path()?;
        let rope = self.document_map.get(path.as_ref())?;
        let veryl = self
            .parsed_documents
            .get(path.as_ref())
            .map(|d| &d.parser.veryl)
            .or_else(|| self.partial_asts.get(path.as_ref()))
            .or_else(|| self.last_valid_asts.get(path.as_ref()).map(|(_, v)| v));
        Some(document_links(&rope, path.as_ref(), veryl))
    }

    fn inlay_hint(&mut self, url: &Url, range: Range) -> Option<Vec<InlayHint>> {
        let path = url.to_file_path()?;
        let path_id = resource_table::get_path_id(path.to_path_buf())?;
        let rope = self.document_map.get(path.as_ref())?;
        let document = self.parsed_documents.get(path.as_ref())?;
        let (evaluated, insights) = document.ir_data(path_id);
        Some(inlay_hints(
            Some(&document.parser.veryl),
            &rope,
            range,
            evaluated,
            insights,
        ))
    }

    fn prepare_call_hierarchy(
        &mut self,
        url: &Url,
        line: usize,
        column: usize,
    ) -> Option<Vec<CallHierarchyItem>> {
        let symbol = self.symbol_at(url, line, column)?;
        let mut sources = HashMap::new();
        prepare_call_hierarchy(&symbol, &mut sources)
    }

    fn incoming_calls(
        &mut self,
        item: &CallHierarchyItem,
    ) -> Option<Vec<CallHierarchyIncomingCall>> {
        if self.background_tasks.is_empty() && self.reference_refresh_at.is_some() {
            self.finish_reference_refresh();
        }
        let mut sources = HashMap::new();
        Some(call_hierarchy_incoming(
            item,
            &self.references.by_symbol,
            &mut sources,
        ))
    }

    fn outgoing_calls(
        &mut self,
        item: &CallHierarchyItem,
    ) -> Option<Vec<CallHierarchyOutgoingCall>> {
        if self.background_tasks.is_empty() && self.reference_refresh_at.is_some() {
            self.finish_reference_refresh();
        }
        let mut sources = HashMap::new();
        let insights: Vec<&IrInsights> = self
            .parsed_documents
            .iter()
            .filter_map(|(path, doc)| {
                let id = resource_table::get_path_id(path.clone())?;
                Some(doc.insights(id))
            })
            .collect();
        Some(call_hierarchy_outgoing(item, &insights, &mut sources))
    }

    fn code_lens(&mut self, url: &Url) -> Option<Vec<CodeLens>> {
        if self.background_tasks.is_empty() && self.reference_refresh_at.is_some() {
            self.finish_reference_refresh();
        }
        let path = url.to_file_path()?;
        let path_id = resource_table::get_path_id(path.to_path_buf())?;
        let rope = self.document_map.get(path.as_ref())?;
        Some(code_lenses(path_id, &rope, &self.references.by_symbol))
    }

    fn code_lens_resolve(&mut self, lens: CodeLens) -> CodeLens {
        resolve_code_lens(lens, &self.references.by_symbol)
    }
}

impl Server {
    fn progress_start(&mut self, msg: &str) {
        if !self.work_done_progress {
            return;
        }

        self.lsp_token += 1;
        let token = NumberOrString::Number(self.lsp_token);
        let begin = WorkDoneProgressBegin {
            title: msg.to_string(),
            cancellable: Some(false),
            message: None,
            percentage: Some(100),
        };

        block_on(self.client.send_request::<request::WorkDoneProgressCreate>(
            WorkDoneProgressCreateParams {
                token: token.clone(),
            },
        ))
        .unwrap();

        block_on(
            self.client
                .send_notification::<notification::Progress>(ProgressParams {
                    token,
                    value: ProgressParamsValue::WorkDone(WorkDoneProgress::Begin(begin)),
                }),
        );
    }

    fn progress_report(&self, msg: &str, pcnt: u32) {
        if !self.work_done_progress {
            return;
        }

        let token = NumberOrString::Number(self.lsp_token);
        let report = WorkDoneProgressReport {
            cancellable: Some(false),
            message: Some(msg.to_string()),
            percentage: Some(pcnt),
        };

        block_on(
            self.client
                .send_notification::<notification::Progress>(ProgressParams {
                    token,
                    value: ProgressParamsValue::WorkDone(WorkDoneProgress::Report(report)),
                }),
        );
    }

    fn progress_done(&self, msg: &str) {
        if !self.work_done_progress {
            return;
        }

        let token = NumberOrString::Number(self.lsp_token);
        let end = WorkDoneProgressEnd {
            message: Some(msg.to_string()),
        };

        block_on(
            self.client
                .send_notification::<notification::Progress>(ProgressParams {
                    token,
                    value: ProgressParamsValue::WorkDone(WorkDoneProgress::End(end)),
                }),
        );
    }

    fn background_analyze(&mut self, path: &PathSet, metadata: &Metadata) {
        let src = path.src.clone();
        // Files open in the editor are analyzed from their buffer by
        // `on_change`; never cache or re-analyze them from disk here.
        if self.document_map.contains_key(&src) {
            return;
        }
        let track_references = path.prj == metadata.project.name;
        let path_id = resource_table::get_path_id(&src);
        // A workspace project can also be a local dependency of another project.
        // Both parsing and cache restore drop the old token scopes. Reuse the
        // indexed file so its saved reference candidates keep their scopes.
        if !track_references
            && let Some(inputs) = path_id.and_then(|id| self.document_inputs.get(&id))
            && inputs.project == path.prj.as_str().into()
        {
            return;
        }
        let Ok(text) = std::fs::read_to_string(&src) else {
            return;
        };
        if track_references
            && let Some(id) = path_id
            && let Some(document) = self.document_inputs.remove(&id)
        {
            symbol_table::remove_imports(&document.imports);
        }

        // A cache hit restores this file's pass1 state, skipping parse.
        let imports = symbol_table::pending_watermark();
        let candidates = reference_table::candidates_len();
        let restored = self
            .incremental
            .get(metadata)
            .is_some_and(|inc| inc.try_restore(path, &text));
        if restored {
            if track_references {
                let id = resource_table::get_path_id(&src).unwrap();
                self.document_inputs
                    .insert(id, DocumentInputs::capture(&path.prj, imports, candidates));
            }
            return;
        }

        // Clear stale state from a previous analysis before re-registering.
        if let Some(src_id) = resource_table::get_path_id(&src) {
            Analyzer::drop_file(src_id, Some(path.prj.as_str().into()));
        }
        // Snapshot the ID counters before parse so the file's pass1 output
        // can be captured as a fragment afterwards.
        let watermark = self
            .incremental
            .get(metadata)
            .map(|_| fragment_cache::watermark());
        if let Some(cacheable) = self.analyze_disk_source(&src, &path.prj, metadata, &text) {
            if let (Some(inc), Some(wm)) = (self.incremental.get(metadata), watermark.as_ref()) {
                inc.capture(path, &text, wm, cacheable);
            }

            block_on(self.client.log_message(
                MessageType::INFO,
                format!("background_analyze: {}", src.to_string_lossy()),
            ));
        }
    }

    fn analyze_disk_source(
        &mut self,
        path: &PathBuf,
        project: &str,
        metadata: &Metadata,
        text: &str,
    ) -> Option<bool> {
        let parser = Parser::parse(text, path).ok()?;
        let analyzer = Analyzer::new(metadata);
        let imports = symbol_table::pending_watermark();
        let candidates = reference_table::candidates_len();
        let errors = analyzer.analyze_pass1(project, &parser.veryl);
        if project == metadata.project.name {
            let id = resource_table::get_path_id(path).unwrap();
            self.document_inputs
                .insert(id, DocumentInputs::capture(project, imports, candidates));
        }
        Some(errors.is_empty())
    }

    fn refresh_project_symbols(&mut self) -> Vec<AnalyzerError> {
        // Imports and constant expressions can depend transitively on any changed
        // source, including files reloaded from disk. Rebuild other buffers lazily.
        for document in self.parsed_documents.values_mut() {
            document.ir_data.take();
        }
        veryl_analyzer::resolved_type_table::clear();
        symbol_table::apply_import(veryl_analyzer::post_pass1_scope::PostPass1Scope::All);
        let imports = self
            .document_inputs
            .values()
            .flat_map(|document| &document.imports)
            .collect();
        symbol_table::reapply_imports(imports);
        let errors = Analyzer::analyze_post_pass1();
        self.post_pass1_errors = errors.clone();
        errors
    }

    fn queue_other_open_diagnostics(&mut self, excluding: Option<&PathBuf>) {
        for entry in &self.document_map {
            let path = entry.key();
            if excluding != Some(path) && self.parsed_documents.contains_key(path) {
                self.dirty_open_diagnostics.insert(path.clone());
            }
        }
    }

    fn update_project_after_disk_change(&mut self) {
        self.refresh_project_symbols();
        self.queue_other_open_diagnostics(None);
        self.reference_refresh_at = Some(Instant::now() + REFERENCE_REFRESH_DELAY);
    }

    fn finish_reference_refresh(&mut self) {
        self.reference_refresh_at = None;
        let candidates = self
            .document_inputs
            .values()
            .flat_map(|document| &document.candidates);
        let references = reference_table::collect_references(candidates);
        self.publish_references(references);
        self.diagnose_dirty_open_documents();
        self.refresh_semantic_tokens();
        self.refresh_code_lens();
        self.refresh_inlay_hints();
    }

    fn diagnose_dirty_open_documents(&mut self) {
        if !self.background_tasks.is_empty() {
            return;
        }
        let dirty: Vec<PathBuf> = std::mem::take(&mut self.dirty_open_diagnostics)
            .into_iter()
            .collect();
        for path in dirty {
            let Some(rope) = self.document_map.get(&path).map(|r| r.clone()) else {
                continue;
            };
            let Some(version) = self.document_versions.get(&path).copied() else {
                continue;
            };
            let Some(url) = Url::from_file_path(&path) else {
                continue;
            };
            let path_id = resource_table::get_path_id(path.clone());
            let Some(document) = self.parsed_documents.get_mut(&path) else {
                continue;
            };
            let mut errors = document.pass1_errors.clone();
            errors.extend(
                self.post_pass1_errors
                    .iter()
                    .filter(|err| err.token_source() == path_id)
                    .cloned(),
            );
            let mut context = Context::default();
            let mut ir = veryl_analyzer::ir::Ir::default();
            errors.append(&mut document.analyzer.analyze_pass2(
                &document.parser.veryl,
                &mut context,
                Some(&mut ir),
            ));
            errors.append(&mut Analyzer::analyze_post_pass2(&ir));
            if let Some(id) = path_id {
                document.ir_data = OnceCell::from((
                    EvaluatedInfo::capture(id, &ir),
                    IrInsights::capture(id, &ir),
                ));
            }
            let diags = self.errors_to_diagnostics(errors, path_id, &rope);
            block_on(self.client.publish_diagnostics(url, diags, Some(version)));
        }
    }

    fn errors_to_diagnostics(
        &self,
        mut errors: Vec<AnalyzerError>,
        path_id: Option<PathId>,
        rope: &Rope,
    ) -> Vec<Diagnostic> {
        let mut diags: Vec<Diagnostic> = errors
            .drain(0..)
            .filter(|x| {
                // Filter errors caused by unresolve error until background completion
                if self.background_tasks.is_empty() {
                    true
                } else {
                    !matches!(
                        x,
                        AnalyzerError::UndefinedIdentifier { .. }
                            | AnalyzerError::UnknownMember { .. }
                            | AnalyzerError::UnassignVariable { .. }
                            | AnalyzerError::UnusedVariable { .. }
                            | AnalyzerError::AnonymousIdentifierUsage { .. }
                            | AnalyzerError::UnevaluableValue { .. }
                            | AnalyzerError::MismatchType { .. }
                            | AnalyzerError::ReferringBeforeDefinition { .. }
                            | AnalyzerError::ReferringInactiveDefinition { .. }
                    )
                }
            })
            // Filter errors caused by background sources
            .filter(|x| x.token_source() == path_id)
            .map(|x| {
                let x: miette::ErrReport = x.into();
                to_diag(x, rope)
            })
            .collect();
        if self.background_tasks.is_empty()
            && let Some(id) = path_id
        {
            diags.extend(inactive_ifdef_diagnostics(id, rope));
        }
        diags
    }

    fn publish_references(&mut self, references: Vec<(SymbolId, Token)>) {
        let mut index = ReferenceIndex::default();
        for &path in self.document_inputs.keys() {
            index.by_file.insert(path, Vec::new());
        }
        for (symbol, token) in references {
            if let TokenSource::File { path, .. } = token.source
                && let Some(file_references) = index.by_file.get_mut(&path)
            {
                file_references.push((symbol, token));
                index.by_symbol.entry(symbol).or_default().push(token);
            }
        }
        symbol_table::for_each_symbol_with_references(|symbol, references| {
            for &token in references {
                if let TokenSource::File { path, .. } = token.source
                    // Implicit references such as the default clock at always_ff
                    // come from IR conversion rather than name resolution.
                    && (!index.by_file.contains_key(&path) || is_keyword_token(token))
                {
                    index.by_symbol.entry(symbol.id).or_default().push(token);
                }
            }
        });
        for references in index.by_symbol.values_mut() {
            references.sort_unstable_by_key(|token| (token.source, token.pos, token.length));
            references.dedup_by_key(|token| (token.source, token.pos, token.length));
        }
        self.references = index;
    }

    fn get_metadata(&mut self, url: &Url) -> Result<Metadata, MetadataError> {
        let path = url
            .to_file_path()
            .ok_or_else(|| MetadataError::FileNotFound(PathBuf::from(url.as_str())))?;
        if let Some(metadata) = self.metadata_map.get(path.as_ref()) {
            return Ok(metadata.to_owned());
        }
        let metadata_path = Metadata::search_from(path.as_ref())?;
        let metadata = Metadata::load(metadata_path)?;
        self.metadata_map
            .insert(path.to_path_buf(), metadata.clone());
        Ok(metadata)
    }

    fn on_change(&mut self, url: &Url, text: &str, version: i32) {
        if let Some(path) = url.to_file_path() {
            let path_buf = path.to_path_buf();
            let rope = Rope::from_str(text);

            if path.starts_with(&self.cache_dir) {
                return;
            }
            self.document_versions.insert(path_buf.clone(), version);

            match self.get_metadata(url) {
                Ok(metadata) => {
                    let prj = &metadata.project.name;
                    // Drop before parse: parse re-registers the text, so
                    // dropping after would erase the just-registered entry.
                    if let Some(path_id) = resource_table::get_path_id(path_buf.clone()) {
                        self.drop_document(path_id, Some(prj));
                    }
                    let diag = match Parser::parse(text, &path) {
                        Ok(x) => {
                            let path_id = resource_table::get_path_id(path_buf.clone());

                            let analyzer = Analyzer::new(&metadata);
                            let mut context = Context::default();
                            let mut ir = veryl_analyzer::ir::Ir::default();
                            let imports = symbol_table::pending_watermark();
                            let candidates = reference_table::candidates_len();
                            let first_symbol = peek_symbol_id() + 1;
                            let pass1_errors = analyzer.analyze_pass1(prj, &x.veryl);
                            let symbol_ids = first_symbol..peek_symbol_id() + 1;
                            let mut errors = pass1_errors.clone();
                            if let Some(path_id) = path_id {
                                self.document_inputs.insert(
                                    path_id,
                                    DocumentInputs::capture(prj, imports, candidates),
                                );
                            }
                            errors.append(&mut self.refresh_project_symbols());
                            errors.append(&mut analyzer.analyze_pass2(
                                &x.veryl,
                                &mut context,
                                Some(&mut ir),
                            ));
                            errors.append(&mut Analyzer::analyze_post_pass2(&ir));
                            if let Some(path_id) = path_id {
                                self.completion_snapshots.insert(
                                    path_buf.clone(),
                                    CompletionSnapshot::capture(
                                        path_id, &rope, &x.veryl, symbol_ids,
                                    ),
                                );
                            }
                            let evaluated = path_id.map(|id| EvaluatedInfo::capture(id, &ir));
                            let insights = path_id.map(|id| IrInsights::capture(id, &ir));
                            let ret = self.errors_to_diagnostics(errors, path_id, &rope);
                            self.partial_asts.remove(&path_buf);
                            self.last_valid_asts
                                .insert(path_buf.clone(), (rope.clone(), x.veryl.clone()));
                            self.parsed_documents.insert(
                                path_buf.clone(),
                                ParsedDocument {
                                    parser: x,
                                    analyzer,
                                    ir_data: OnceCell::from((
                                        evaluated.unwrap_or_default(),
                                        insights.unwrap_or_default(),
                                    )),
                                    pass1_errors,
                                },
                            );
                            ret
                        }
                        Err(_first_err) => {
                            self.parsed_documents.remove(path.as_ref());
                            let tolerant = Parser::parse_tolerant(text, &path);
                            if let Some(partial) = tolerant.parser {
                                self.partial_asts.insert(path_buf.clone(), partial.veryl);
                            } else {
                                self.partial_asts.remove(&path_buf);
                            }
                            self.refresh_project_symbols();
                            tolerant
                                .errors
                                .into_iter()
                                .map(|err| to_diag(err.into(), &rope))
                                .collect()
                        }
                    };

                    block_on(
                        self.client
                            .publish_diagnostics(url.clone(), diag, Some(version)),
                    );
                    if self.background_tasks.is_empty() {
                        self.queue_other_open_diagnostics(Some(&path_buf));
                        self.reference_refresh_at = Some(Instant::now() + REFERENCE_REFRESH_DELAY);
                    } else {
                        self.pending_diagnostics.insert(url.clone(), version);
                    }
                }
                Err(err) => {
                    block_on(self.client.log_message(
                        MessageType::ERROR,
                        format!(
                            "failed to load metadata: {}: {}",
                            url.as_str(),
                            error_chain(&err)
                        ),
                    ));
                }
            }

            self.document_map.insert(path_buf, rope);
        }
    }

    fn on_remove(&mut self, url: Url) {
        if let Some(path) = url.to_file_path() {
            let path_buf = path.to_path_buf();
            self.last_valid_asts.remove(&path_buf);
            self.partial_asts.remove(&path_buf);
            self.document_versions.remove(&path_buf);
            self.dirty_open_diagnostics.remove(&path_buf);
            if let Some(path_id) = resource_table::get_path_id(path_buf) {
                self.completion_snapshots.remove(path.as_ref());
                self.drop_document(path_id, None);
                if self.background_tasks.is_empty() {
                    self.update_project_after_disk_change();
                }
            }
        }
    }

    fn drop_document(&mut self, path: PathId, project: Option<&str>) {
        self.references.by_file.remove(&path);
        if let Some(document) = self.document_inputs.remove(&path) {
            symbol_table::remove_imports(&document.imports);
        }
        Analyzer::drop_file(path, project.map(Into::into));
    }
}

fn error_chain(err: &dyn std::error::Error) -> String {
    let mut message = err.to_string();
    let mut source = err.source();
    while let Some(x) = source {
        message.push_str(&format!(": {x}"));
        source = x.source();
    }
    message
}

fn to_diag(err: miette::ErrReport, rope: &Rope) -> Diagnostic {
    let miette_diag: &dyn miette::Diagnostic = err.as_ref();

    let (primary, participants) = miette_diag
        .labels()
        .map(|mut it| (it.next(), it.collect::<Vec<_>>()))
        .unwrap_or((None, Vec::new()));

    let range = primary
        .as_ref()
        .map(|label| byte_range(rope, label.offset(), label.len()))
        .unwrap_or_default();

    // Non-primary labels and related diagnostics become navigable
    // related-information.
    let mut related: Vec<_> = miette_diag
        .source_code()
        .map(|sc| {
            participants
                .iter()
                .filter_map(|label| label_to_related(label, sc))
                .collect()
        })
        .unwrap_or_default();
    for diag in miette_diag.related().into_iter().flatten() {
        let (Some(sc), Some(labels)) = (diag.source_code(), diag.labels()) else {
            continue;
        };
        for label in labels {
            if let Some(mut x) = label_to_related(&label, sc) {
                x.message = diag.to_string();
                related.push(x);
            }
        }
    }
    let related_information = (!related.is_empty()).then_some(related);

    let code = miette_diag
        .code()
        .map(|d| NumberOrString::String(format!("{d}")));
    let code_description = miette_diag
        .url()
        .and_then(|url| Url::from_str(&url.to_string()).ok())
        .map(|href| CodeDescription { href });

    let mut tags = None;
    let mut data = None;
    let (severity, message) = if let Some(x) = err.downcast_ref::<ParserError>() {
        let msg = match x {
            ParserError::SyntaxError(x) => {
                use miette::Diagnostic;
                if let Some(help) = x.help()
                    && !help.to_string().is_empty()
                {
                    format!("Syntax Error: {x}\nhelp: {help}")
                } else {
                    format!("Syntax Error: {x}")
                }
            }
            ParserError::ParserError(x) => {
                format!("Syntax Error: {x}")
            }
            ParserError::LexerError(x) => {
                format!("Syntax Error: {x}")
            }
            ParserError::UserError(x) => {
                format!("Syntax Error: {x}")
            }
        };
        (DiagnosticSeverity::ERROR, msg)
    } else if let Some(x) = err.downcast_ref::<AnalyzerError>() {
        use miette::Diagnostic;
        if matches!(
            x,
            AnalyzerError::UnusedVariable { .. } | AnalyzerError::UnusedReturn { .. }
        ) {
            tags = Some(vec![DiagnosticTag::UNNECESSARY]);
        }
        if let AnalyzerError::UnusedVariable {
            renamed: Some(renamed),
            ..
        } = x
        {
            data = Some(json!({ "unusedRename": renamed }));
        }
        let (severity, text) = match x.severity() {
            Some(miette::Severity::Error) => (DiagnosticSeverity::ERROR, "Error"),
            Some(miette::Severity::Warning) => (DiagnosticSeverity::WARNING, "Warning"),
            Some(miette::Severity::Advice) => (DiagnosticSeverity::HINT, "Hint"),
            None => (DiagnosticSeverity::ERROR, "Error"),
        };
        (severity, format!("Semantic {text}: {err}"))
    } else {
        (DiagnosticSeverity::ERROR, format!("Semantic Error: {err}"))
    };

    Diagnostic {
        range,
        severity: Some(severity),
        code,
        code_description,
        source: Some(String::from("veryl-ls")),
        message,
        related_information,
        tags,
        data,
    }
}

fn lsp_symbol_kind(kind: &VerylSymbolKind) -> SymbolKind {
    match kind {
        VerylSymbolKind::Port(_)
        | VerylSymbolKind::Variable(_)
        | VerylSymbolKind::StructMember(_)
        | VerylSymbolKind::UnionMember(_)
        | VerylSymbolKind::Genvar
        | VerylSymbolKind::ModportVariableMember(_) => SymbolKind::VARIABLE,
        VerylSymbolKind::Module(_)
        | VerylSymbolKind::AliasModule(_)
        | VerylSymbolKind::GenericInstance(_)
        | VerylSymbolKind::Test(_)
        | VerylSymbolKind::TbComponent(_) => SymbolKind::MODULE,
        VerylSymbolKind::Interface(_)
        | VerylSymbolKind::AliasInterface(_)
        | VerylSymbolKind::Modport(_) => SymbolKind::INTERFACE,
        VerylSymbolKind::Function(_)
        | VerylSymbolKind::ModportFunctionMember(_)
        | VerylSymbolKind::SystemFunction(_) => SymbolKind::FUNCTION,
        VerylSymbolKind::Parameter(_) | VerylSymbolKind::ProjectProperty(_) => SymbolKind::CONSTANT,
        VerylSymbolKind::Instance(_) => SymbolKind::OBJECT,
        VerylSymbolKind::Block
        | VerylSymbolKind::SystemVerilog
        | VerylSymbolKind::Namespace
        | VerylSymbolKind::Embed
        | VerylSymbolKind::PropNamespace => SymbolKind::NAMESPACE,
        VerylSymbolKind::Package(_) | VerylSymbolKind::AliasPackage(_) => SymbolKind::PACKAGE,
        VerylSymbolKind::Struct(_) | VerylSymbolKind::Union(_) => SymbolKind::STRUCT,
        VerylSymbolKind::Enum(_) => SymbolKind::ENUM,
        VerylSymbolKind::EnumMember(_) | VerylSymbolKind::EnumMemberMangled => {
            SymbolKind::ENUM_MEMBER
        }
        VerylSymbolKind::TypeDef(_)
        | VerylSymbolKind::GenericParameter(_)
        | VerylSymbolKind::GenericConst(_)
        | VerylSymbolKind::ClockDomain => SymbolKind::TYPE_PARAMETER,
    }
}

fn score_symbol_match(name: &str, query_lower: &str) -> Option<i32> {
    if query_lower.is_empty() {
        return Some(1);
    }
    let name_lower = name.to_ascii_lowercase();
    if name_lower == query_lower {
        return Some(1000);
    }
    if name_lower.starts_with(query_lower) {
        return Some(800 - name_lower.len() as i32);
    }
    if let Some(pos) = name_lower.find(query_lower) {
        return Some(600 - pos as i32 - name_lower.len() as i32);
    }
    let mut q_chars = query_lower.chars().peekable();
    for c in name_lower.chars() {
        if q_chars.peek() == Some(&c) {
            q_chars.next();
            if q_chars.peek().is_none() {
                return Some(300 - name_lower.len() as i32);
            }
        }
    }
    None
}

fn symbol_full_range(symbol: &Symbol) -> Option<TokenRange> {
    match &symbol.kind {
        VerylSymbolKind::Module(x) => Some(x.range),
        VerylSymbolKind::Interface(x) => Some(x.range),
        VerylSymbolKind::Package(x) => Some(x.range),
        VerylSymbolKind::Function(x) => Some(x.range),
        _ => None,
    }
}

fn to_token_range(range: &TokenRange, sources: &mut HashMap<TokenSource, Rope>) -> Option<Range> {
    let text = sources
        .entry(range.beg.source)
        .or_insert_with(|| Rope::from_str(&range.beg.source.get_text()));
    let start = byte_range(text, range.beg.pos as usize, range.beg.length as usize).start;
    let end = byte_range(text, range.end.pos as usize, range.end.length as usize).end;
    Some(Range::new(start, end))
}

fn label_to_related(
    label: &miette::LabeledSpan,
    source_code: &dyn miette::SourceCode,
) -> Option<DiagnosticRelatedInformation> {
    let sc = source_code.read_span(label.inner(), 1, 0).ok()?;
    let uri = Url::from_file_path(sc.name()?)?;
    let text = std::str::from_utf8(sc.data()).ok()?;
    let offset = label.offset().checked_sub(sc.span().offset())?;
    let mut range = byte_range(&Rope::from_str(text), offset, label.len());
    range.start.line += sc.line() as u32;
    range.end.line += sc.line() as u32;
    Some(DiagnosticRelatedInformation {
        location: Location { uri, range },
        message: label.label().unwrap_or("").to_string(),
    })
}

fn to_location(token: &Token, sources: &mut HashMap<TokenSource, Rope>) -> Option<Location> {
    let uri = Url::from_file_path(token.source.to_string())?;
    let text = sources
        .entry(token.source)
        .or_insert_with(|| Rope::from_str(&token.source.get_text()));
    let range = byte_range(text, token.pos as usize, token.length as usize);
    Some(Location { uri, range })
}

fn completion_item_operator(
    line: usize,
    column: usize,
    label: &str,
    detail: &str,
) -> CompletionItem {
    let line = (line - 1) as u32;
    let character = (column - 1) as u32;
    let start = Position { line, character };
    let end = Position { line, character };
    let text_edit = CompletionTextEdit::Edit(TextEdit {
        range: Range { start, end },
        new_text: label.to_string(),
    });
    CompletionItem {
        label: label.to_string(),
        kind: Some(CompletionItemKind::OPERATOR),
        detail: Some(detail.to_string()),
        text_edit: Some(text_edit),
        ..Default::default()
    }
}

fn completion_operator(line: usize, column: usize, trigger: &str) -> Option<CompletionResponse> {
    let l = line;
    let c = column;
    match trigger {
        "<" => {
            let items = vec![
                completion_item_operator(l, c, "=", "less than equal"),
                completion_item_operator(l, c, ":", "less than"),
                completion_item_operator(l, c, "<<", "arithmetic left shift"),
                completion_item_operator(l, c, "<<=", "arithmetic left shift assignment"),
                completion_item_operator(l, c, "<", "logical left shift"),
                completion_item_operator(l, c, "<=", "logical left shift assignment"),
            ];
            Some(CompletionResponse::Array(items))
        }
        ">" => {
            let items = vec![
                completion_item_operator(l, c, "=", "greater than equal"),
                completion_item_operator(l, c, ":", "greater than"),
                completion_item_operator(l, c, ">>", "arithmetic right shift"),
                completion_item_operator(l, c, ">>=", "arithmetic right shift assignment"),
                completion_item_operator(l, c, ">", "logical right shift"),
                completion_item_operator(l, c, ">=", "logical right shift assignment"),
            ];
            Some(CompletionResponse::Array(items))
        }
        "=" => {
            let items = vec![
                completion_item_operator(l, c, "=", "logical equality"),
                completion_item_operator(l, c, "==", "case equality"),
                completion_item_operator(l, c, "=?", "wildcard equality"),
            ];
            Some(CompletionResponse::Array(items))
        }
        "!" => {
            let items = vec![
                completion_item_operator(l, c, "=", "logical inequality"),
                completion_item_operator(l, c, "==", "case inequality"),
                completion_item_operator(l, c, "=?", "wildcard inequality"),
            ];
            Some(CompletionResponse::Array(items))
        }
        _ => None,
    }
}

fn member_field_items(members: &[SymbolId]) -> Vec<CompletionItem> {
    members
        .iter()
        .filter_map(|id| symbol_table::get(*id))
        .map(|symbol| {
            let label = symbol.token.text.to_string();
            let documentation = (!symbol.doc_comment.is_empty()).then(|| {
                Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: symbol.doc_comment.format(false),
                })
            });
            CompletionItem {
                label: label.clone(),
                kind: Some(CompletionItemKind::FIELD),
                detail: Some(format!("{}", symbol.kind)),
                documentation,
                insert_text: Some(label),
                data: Some(json!({ "symbolId": symbol.id.0 })),
                ..Default::default()
            }
        })
        .collect()
}

fn get_member(symbol: &Symbol) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    match &symbol.kind {
        VerylSymbolKind::Modport(x) => items.extend(member_field_items(&x.members)),
        VerylSymbolKind::Struct(x) => items.extend(member_field_items(&x.members)),
        VerylSymbolKind::Union(x) => items.extend(member_field_items(&x.members)),
        VerylSymbolKind::Interface(_) => {
            let ns = symbol.inner_namespace();
            for member in symbol_table::get_filtered(|s| {
                s.namespace.paths == ns.paths
                    && matches!(
                        s.kind,
                        VerylSymbolKind::Variable(_)
                            | VerylSymbolKind::Function(_)
                            | VerylSymbolKind::Modport(_)
                    )
            }) {
                let label = member.token.text.to_string();
                let kind = match member.kind {
                    VerylSymbolKind::Function(_) => CompletionItemKind::METHOD,
                    VerylSymbolKind::Modport(_) => CompletionItemKind::INTERFACE,
                    _ => CompletionItemKind::FIELD,
                };
                items.push(CompletionItem {
                    label: label.clone(),
                    kind: Some(kind),
                    detail: Some(format!("{}", member.kind)),
                    insert_text: Some(label),
                    data: Some(json!({ "symbolId": member.id.0 })),
                    ..Default::default()
                });
            }
        }
        VerylSymbolKind::TbComponent(x) => {
            if let TbComponentKind::External(key) = x.kind {
                if let Some(manifest) = component_manifest_table::get(key) {
                    items.append(&mut component_method_items(&manifest));
                }
            } else {
                // Builtin component methods are registered as function
                // symbols under the component's namespace.
                let mut namespace = symbol.namespace.clone();
                namespace.push(symbol.token.text);
                for method in symbol_table::get_all() {
                    if method.namespace.paths == namespace.paths
                        && matches!(method.kind, VerylSymbolKind::Function(_))
                    {
                        let label = method.token.text.to_string();
                        let item = CompletionItem {
                            label: label.clone(),
                            kind: Some(CompletionItemKind::METHOD),
                            detail: Some(format!("{}", method.kind)),
                            insert_text: Some(label),
                            data: Some(json!({ "symbolId": method.id.0 })),
                            ..Default::default()
                        };
                        items.push(item);
                    }
                }
            }
        }
        _ => (),
    }
    items
}

fn component_method_items(manifest: &ComponentManifest) -> Vec<CompletionItem> {
    manifest
        .methods
        .iter()
        .map(|method| {
            let args: Vec<_> = method
                .args
                .iter()
                .map(|arg| format!("{}: {}", arg.name, arg.ty))
                .collect();
            let documentation = method.doc.as_ref().map(|doc| {
                Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: doc.clone(),
                })
            });
            let ret = method.ret_suffix();
            CompletionItem {
                label: method.name.clone(),
                kind: Some(CompletionItemKind::METHOD),
                detail: Some(format!("{}({}){}", method.name, args.join(", "), ret)),
                documentation,
                insert_text: Some(method.name.clone()),
                ..Default::default()
            }
        })
        .collect()
}

/// Instantiation text for an external component: method-only components are
/// declared with `var`, clocked ones with `inst` and port connections.
/// Required parameters are included so the inserted text names everything
/// that must be filled in.
fn component_new_text(name: &str, manifest: Option<&ComponentManifest>) -> String {
    if let Some(manifest) = manifest
        && manifest.kind.as_deref() == Some("method_only")
    {
        let args = generic_arg_placeholders(manifest);
        if args.is_empty() {
            format!("{name};")
        } else {
            format!("{name}::<{args}>;")
        }
    } else {
        let mut params = String::new();
        let mut ports = String::new();
        if let Some(manifest) = manifest {
            for param in manifest.params.iter().filter(|x| !x.optional) {
                params.push_str(&format!("{}: , ", param.name));
            }
            for port in &manifest.ports {
                ports.push_str(&format!("{}, ", port.name));
            }
            // Group members connect through one `<group>: ` connection.
            for group in &manifest.groups {
                ports.push_str(&format!("{}: , ", group.name));
            }
        }
        if params.is_empty() {
            format!("{name} ({ports});")
        } else {
            format!("{name} #({params}) ({ports});")
        }
    }
}

/// Positional generic arguments of a `var` component declaration must cover
/// every required parameter; parameter names stand in as placeholders.
fn generic_arg_placeholders(manifest: &ComponentManifest) -> String {
    match manifest.params.iter().rposition(|x| !x.optional) {
        Some(last_required) => manifest.params[..=last_required]
            .iter()
            .map(|x| x.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        None => String::new(),
    }
}

fn completion_symbol(
    metadata: &Metadata,
    container: Option<&Namespace>,
    lexical: Option<&Namespace>,
    site: CompletionSite,
    snippet_support: bool,
    resolve_support: bool,
) -> Vec<CompletionItem> {
    let mut items = Vec::new();

    // Not interned yet when no source of the project has been analyzed, e.g. every open
    // file has a syntax error.
    let prj = resource_table::insert_str(&metadata.project.name);

    for symbol in symbol_table::get_filtered(|_| true) {
        if is_anonymous_text(symbol.token.text)
            || matches!(symbol.kind, VerylSymbolKind::EnumMemberMangled)
        {
            continue;
        }
        if !site_allows_symbol(site, &symbol.kind) {
            continue;
        }
        let top_level_item = symbol.namespace.paths.len() <= 1;
        let current_item = if is_variable(&symbol) {
            lexical
                .or(container)
                .is_some_and(|namespace| visible_in(&symbol, namespace))
        } else {
            container.is_some_and(|namespace| symbol.namespace.included(namespace))
        };
        // External components live under `$comp::(<project>::)?`, which
        // is deeper than the top-level filter allows for the dependency form.
        let external_component = matches!(
            &symbol.kind,
            VerylSymbolKind::TbComponent(x) if matches!(x.kind, TbComponentKind::External(_))
        );

        if top_level_item || current_item || external_component {
            let in_own_project =
                symbol.namespace.paths.is_empty() || symbol.namespace.paths[0] == prj;
            let prefix = if in_own_project || current_item {
                "".to_string()
            } else if external_component {
                symbol
                    .namespace
                    .paths
                    .iter()
                    .map(|x| format!("{x}::"))
                    .collect()
            } else {
                format!("{}::", symbol.namespace.paths[0])
            };
            let name_str = symbol.token.text.to_string();
            let (new_text, kind, insert_text_format) = match &symbol.kind {
                VerylSymbolKind::Module(x) if !x.is_proto => {
                    let (text, fmt) =
                        format_module_inst_text(&prefix, &name_str, &x.ports, snippet_support);
                    (text, Some(CompletionItemKind::CLASS), fmt)
                }
                VerylSymbolKind::Interface(x) if !x.is_proto => {
                    let text = if snippet_support {
                        format!("{prefix}{name_str} ();$0")
                    } else {
                        format!("{prefix}{name_str} ();")
                    };
                    (
                        text,
                        Some(CompletionItemKind::INTERFACE),
                        snippet_support.then_some(InsertTextFormat::SNIPPET),
                    )
                }
                VerylSymbolKind::Package(x) if !x.is_proto => {
                    let text = format!("{prefix}{name_str}::");
                    (text, Some(CompletionItemKind::MODULE), None)
                }
                VerylSymbolKind::TbComponent(x) => {
                    if let TbComponentKind::External(key) = x.kind {
                        let manifest = component_manifest_table::get(key);
                        let text =
                            component_new_text(&format!("{prefix}{name_str}"), manifest.as_deref());
                        (text, Some(CompletionItemKind::CLASS), None)
                    } else {
                        let text = format!("{prefix}{name_str}");
                        (text, None, None)
                    }
                }
                VerylSymbolKind::Port(_)
                | VerylSymbolKind::Variable(_)
                | VerylSymbolKind::Parameter(_) => {
                    let text = format!("{prefix}{name_str}");
                    (text, Some(CompletionItemKind::VARIABLE), None)
                }
                VerylSymbolKind::Function(x) if !x.is_proto => {
                    let text = format!("{prefix}{name_str}");
                    (text, Some(CompletionItemKind::FUNCTION), None)
                }
                VerylSymbolKind::SystemFunction(_) => {
                    let text = format!("{prefix}{name_str}");
                    (text, Some(CompletionItemKind::FUNCTION), None)
                }
                VerylSymbolKind::Struct(_) | VerylSymbolKind::Union(_) => {
                    let text = format!("{prefix}{name_str}");
                    (text, Some(CompletionItemKind::STRUCT), None)
                }
                VerylSymbolKind::Enum(_) => {
                    let text = format!("{prefix}{name_str}");
                    (text, Some(CompletionItemKind::ENUM), None)
                }
                VerylSymbolKind::TypeDef(_) | VerylSymbolKind::GenericParameter(_) => {
                    let text = format!("{prefix}{name_str}");
                    (text, Some(CompletionItemKind::TYPE_PARAMETER), None)
                }
                _ => {
                    let text = format!("{prefix}{name_str}");
                    (text, None, None)
                }
            };

            let label = format!("{prefix}{name_str}");
            let tier = if current_item && is_variable(&symbol) {
                '0'
            } else if current_item {
                '1'
            } else if in_own_project {
                '2'
            } else {
                '3'
            };
            let sort_text = Some(format!("{tier}_{label}"));
            let detail = Some(format!("{}", symbol.kind));
            let documentation = if resolve_support {
                None
            } else if !symbol.doc_comment.is_empty() {
                let content = MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: symbol.doc_comment.format(false),
                };
                Some(Documentation::MarkupContent(content))
            } else {
                component_documentation(&symbol)
            };

            let item = CompletionItem {
                label,
                kind,
                detail,
                documentation,
                sort_text,
                insert_text: Some(new_text),
                insert_text_format,
                data: Some(json!({ "symbolId": symbol.id.0 })),
                ..Default::default()
            };
            items.push(item);
        }
    }

    items
}

fn current_namespace(url: &Url, line: usize, column: usize) -> Option<Namespace> {
    let path = url.to_file_path()?;
    let url = resource_table::get_path_id(path.to_path_buf())?;

    symbol_table::get_filtered(|symbol| {
        scope_range(symbol).is_some_and(|range| range.include(url, line as u32, column as u32))
    })
    .into_iter()
    .max_by_key(|symbol| symbol.namespace.depth())
    .map(|symbol| symbol.inner_namespace())
}

/// Replaces the typed text that each item's insert text starts with, so `$cl` completes to
/// `$clog2` and `$tb::c` to `$tb::clock_gen` instead of keeping the `$` / `$tb::` typed before
/// the editor's word, which does not include `$` or `:`.
fn set_completion_edit_ranges(
    items: &mut [CompletionItem],
    text: &str,
    line: usize,
    column: usize,
) {
    let before: Vec<char> = text.chars().take(column - 1).collect();
    let is_word = |c: &char| c.is_alphanumeric() || *c == '_';
    let is_path = |c: &char| is_word(c) || *c == '$' || *c == ':';
    let word_len = before.iter().rev().take_while(|c| is_word(c)).count();
    let path_len = before.iter().rev().take_while(|c| is_path(c)).count();

    let line = (line - 1) as u32;
    let end = Position::new(line, utf16_column(text, column));
    for item in items.iter_mut() {
        let Some(new_text) = item.insert_text.take() else {
            continue;
        };
        let replace_len = (word_len..=path_len)
            .rev()
            .find(|&len| {
                let typed: String = before[before.len() - len..].iter().collect();
                new_text.starts_with(&typed)
            })
            .unwrap_or(word_len);
        let start = Position::new(line, utf16_column(text, column - replace_len));
        item.text_edit = Some(CompletionTextEdit::Edit(TextEdit {
            range: Range::new(start, end),
            new_text,
        }));
    }
}

fn completion_keyword(site: CompletionSite) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    for keyword in KEYWORDS {
        if !site_allows_keyword(site, keyword) {
            continue;
        }
        let label = keyword.to_string();
        let insert_text = Some(label.clone());

        let item = CompletionItem {
            label: keyword.to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            detail: None,
            sort_text: Some(format!("4_{keyword}")),
            insert_text,
            ..Default::default()
        };
        items.push(item);
    }

    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use veryl_metadata::component_manifest::{
        ManifestGroup, ManifestMember, ManifestMethod, ManifestParam, ManifestPort,
    };
    use veryl_parser::veryl_grammar_trait::Veryl;

    #[test]
    fn semantic_tokens_include_declarations_and_cross_file_references() {
        use semantic_legend::{DECLARATION, READONLY, TokenType};

        let definitions = "package Types {
    enum State { Idle, Busy, }
    struct Frame { state: State, }
    type Word = logic<8>;
    const WIDTH: u32 = 8;
    function idle() -> State { return State::Idle; }
}
pub module Child #(
    param WIDTH: u32 = 8,
    param LANES: u32 = 1,
) (i: input logic<WIDTH>, enable: input logic) {}
";
        let uses = "module Top #(param WIDTH: u32 = 8) (
    out: output logic,
    i: input logic<WIDTH>,
    enabled: input logic,
) {
    /* 🦀 */ let _state: Types::State = Types::State::Idle;
    var _frame: Types::Frame;
    var _word: Types::Word;
    let _call: Types::State = Types::idle();
    let _width: u32 = Types::WIDTH;
    inst child:
        Child #(WIDTH, LANES: WIDTH) (i, enable: enabled);
    assign out = 0;
}
";
        let metadata = Metadata::create_default("semantic_test").unwrap();
        let analyzer = Analyzer::new(&metadata);
        let types = Parser::parse(definitions, &"types.veryl").unwrap();
        let top = Parser::parse(uses, &"top.veryl").unwrap();
        for syntax in [&types.veryl, &top.veryl] {
            let errors = analyzer.analyze_pass1("semantic_test", syntax);
            assert!(errors.is_empty(), "{errors:?}");
        }
        let errors = Analyzer::analyze_post_pass1();
        assert!(errors.is_empty(), "{errors:?}");

        fn decode(path: &str, source: &str, syntax: &Veryl) -> Vec<(String, u32, u32)> {
            let lines: Vec<Vec<u16>> = source
                .lines()
                .map(|line| line.encode_utf16().collect())
                .collect();
            let tokens = collect_semantic_tokens(
                resource_table::get_path_id(PathBuf::from(path)).unwrap(),
                None,
                Some(syntax),
            );
            let mut line = 0;
            let mut column = 0;
            let mut previous_end = 0;
            tokens
                .into_iter()
                .map(|token| {
                    line += token.delta_line;
                    if token.delta_line == 0 {
                        column += token.delta_start;
                    } else {
                        column = token.delta_start;
                        previous_end = 0;
                    }
                    assert!(column >= previous_end && token.length != 0);
                    previous_end = column + token.length;
                    let name = String::from_utf16(
                        &lines[line as usize][column as usize..previous_end as usize],
                    )
                    .unwrap();
                    (name, token.token_type, token.token_modifiers_bitset)
                })
                .collect()
        }

        let tokens = decode("types.veryl", definitions, &types.veryl);
        for (name, kind, modifiers) in [
            ("State", TokenType::Enum, DECLARATION),
            ("Idle", TokenType::EnumMember, DECLARATION),
            ("Frame", TokenType::Struct, DECLARATION),
            ("Word", TokenType::Type, DECLARATION),
            ("WIDTH", TokenType::Variable, DECLARATION | READONLY),
            ("idle", TokenType::Function, DECLARATION),
        ] {
            assert!(
                tokens.contains(&(name.into(), kind as u32, modifiers)),
                "{tokens:?}"
            );
        }

        let expected = [
            ("WIDTH", TokenType::Variable, DECLARATION | READONLY),
            ("out", TokenType::Property, DECLARATION),
            ("i", TokenType::Property, DECLARATION),
            ("WIDTH", TokenType::Variable, READONLY),
            ("enabled", TokenType::Property, DECLARATION),
            ("_state", TokenType::Variable, DECLARATION),
            ("Types", TokenType::Namespace, 0),
            ("State", TokenType::Enum, 0),
            ("Types", TokenType::Namespace, 0),
            ("State", TokenType::Enum, 0),
            ("Idle", TokenType::EnumMember, 0),
            ("_frame", TokenType::Variable, DECLARATION),
            ("Types", TokenType::Namespace, 0),
            ("Frame", TokenType::Struct, 0),
            ("_word", TokenType::Variable, DECLARATION),
            ("Types", TokenType::Namespace, 0),
            ("Word", TokenType::Type, 0),
            ("_call", TokenType::Variable, DECLARATION),
            ("Types", TokenType::Namespace, 0),
            ("State", TokenType::Enum, 0),
            ("Types", TokenType::Namespace, 0),
            ("idle", TokenType::Function, 0),
            ("_width", TokenType::Variable, DECLARATION),
            ("Types", TokenType::Namespace, 0),
            ("WIDTH", TokenType::Variable, READONLY),
            ("Child", TokenType::Type, 0),
            ("WIDTH", TokenType::Variable, READONLY),
            ("LANES", TokenType::Parameter, 0),
            ("WIDTH", TokenType::Variable, READONLY),
            ("i", TokenType::Property, 0),
            ("enable", TokenType::Parameter, 0),
            ("enabled", TokenType::Property, 0),
            ("out", TokenType::Property, 0),
        ]
        .map(|(name, kind, modifiers)| (name.into(), kind as u32, modifiers));
        assert_eq!(decode("top.veryl", uses, &top.veryl), expected);
    }

    fn manifest() -> ComponentManifest {
        ComponentManifest {
            kind: Some("clocked".to_string()),
            doc: Some("Golden model checker.".to_string()),
            ports: vec![
                ManifestPort {
                    name: "clk".to_string(),
                    dir: "input".to_string(),
                    role: Some("clock".to_string()),
                    doc: Some("Sampling clock.".to_string()),
                },
                ManifestPort {
                    name: "q".to_string(),
                    dir: "output".to_string(),
                    role: None,
                    doc: None,
                },
            ],
            params: vec![ManifestParam {
                name: "XLEN".to_string(),
                ty: "u64".to_string(),
                optional: false,
                doc: None,
            }],
            methods: vec![ManifestMethod {
                name: "load".to_string(),
                args: vec![ManifestParam {
                    name: "path".to_string(),
                    ty: "str".to_string(),
                    optional: false,
                    doc: None,
                }],
                ret: Some("u64".to_string()),
                ret_width: None,
                doc: Some("Load an ELF file.".to_string()),
            }],
            requires: vec![],
            groups: vec![],
        }
    }

    fn edit_range(line_text: &str, insert_text: &str) -> (u32, u32, String) {
        let mut items = vec![CompletionItem {
            label: insert_text.to_string(),
            insert_text: Some(insert_text.to_string()),
            ..Default::default()
        }];
        let column = line_text.chars().count() + 1;
        set_completion_edit_ranges(&mut items, line_text, 3, column);
        let Some(CompletionTextEdit::Edit(edit)) = items[0].text_edit.take() else {
            panic!("expected a text edit");
        };
        assert_eq!(items[0].insert_text, None);
        assert_eq!(edit.range.start.line, 2);
        (
            edit.range.start.character,
            edit.range.end.character,
            edit.new_text,
        )
    }

    #[test]
    fn completion_replaces_typed_dollar_prefix() {
        assert_eq!(
            edit_range("    a = $cl", "$clog2"),
            (8, 11, "$clog2".to_string())
        );
        assert_eq!(
            edit_range("    inst c: $tb::c", "$tb::clock_gen"),
            (12, 18, "$tb::clock_gen".to_string())
        );
    }

    #[test]
    fn completion_falls_back_to_the_typed_word() {
        assert_eq!(
            edit_range("    x = pkg::fo", "foo"),
            (13, 15, "foo".to_string())
        );
        assert_eq!(
            edit_range("    x = clk", "clock"),
            (8, 11, "clock".to_string())
        );
        assert_eq!(
            edit_range("    x = cl", "$clog2"),
            (8, 10, "$clog2".to_string())
        );
        assert_eq!(
            edit_range("    x = ", "module"),
            (8, 8, "module".to_string())
        );
    }

    #[test]
    fn metadata_error_names_the_bad_key() {
        let err = "[project]
name = \"t\"
version = \"0.1.0\"

[test]
no_such_option = true
"
        .parse::<Metadata>()
        .unwrap_err();
        let message = error_chain(&err);
        assert!(message.starts_with("toml load failed: "), "{message}");
        assert!(message.contains("line 6, column 1"), "{message}");
        assert!(message.contains("no_such_option"), "{message}");
        assert!(!message.contains("version = "), "{message}");
    }

    #[test]
    fn metadata_error_includes_io_cause() {
        let err = MetadataError::file_io(
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied"),
            &PathBuf::from("/prj/Veryl.toml"),
        );
        assert_eq!(
            error_chain(&err),
            "file I/O error (/prj/Veryl.toml): permission denied"
        );
    }

    #[test]
    fn component_method_completion() {
        let items = component_method_items(&manifest());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "load");
        assert_eq!(items[0].detail.as_deref(), Some("load(path: str) -> u64"));
        assert_eq!(items[0].insert_text.as_deref(), Some("load"));
        let Some(Documentation::MarkupContent(doc)) = &items[0].documentation else {
            panic!("expected markdown documentation");
        };
        assert_eq!(doc.value, "Load an ELF file.");
    }

    #[test]
    fn component_inst_text() {
        let text = component_new_text("$comp::x", Some(&manifest()));
        assert_eq!(text, "$comp::x #(XLEN: , ) (clk, q, );");

        let mut method_only = manifest();
        method_only.kind = Some("method_only".to_string());
        let text = component_new_text("$comp::x", Some(&method_only));
        assert_eq!(text, "$comp::x::<XLEN>;");

        let text = component_new_text("$comp::x", None);
        assert_eq!(text, "$comp::x ();");
    }

    #[test]
    fn component_inst_text_collapses_port_groups() {
        let mut grouped = manifest();
        grouped.params.clear();
        grouped.groups.push(ManifestGroup {
            name: "axi".to_string(),
            interface: "$std::axi4_if".to_string(),
            modport: "monitor".to_string(),
            members: vec![
                ManifestMember {
                    member: "awvalid".to_string(),
                    dir: "input".to_string(),
                    doc: None,
                },
                ManifestMember {
                    member: "awready".to_string(),
                    dir: "input".to_string(),
                    doc: None,
                },
            ],
            doc: None,
        });
        let text = component_new_text("$comp::x", Some(&grouped));
        assert_eq!(text, "$comp::x (clk, q, axi: , );");
    }

    #[test]
    fn component_inst_text_optional_params() {
        let mut optional = manifest();
        optional.params[0].optional = true;
        let text = component_new_text("$comp::x", Some(&optional));
        assert_eq!(text, "$comp::x (clk, q, );");

        optional.kind = Some("method_only".to_string());
        let text = component_new_text("$comp::x", Some(&optional));
        assert_eq!(text, "$comp::x;");

        // Positional generic arguments must reach the last required
        // parameter, spanning optional ones before it.
        optional.params.push(ManifestParam {
            name: "DEPTH".to_string(),
            ty: "u64".to_string(),
            optional: false,
            doc: None,
        });
        let text = component_new_text("$comp::x", Some(&optional));
        assert_eq!(text, "$comp::x::<XLEN, DEPTH>;");
    }

    #[test]
    fn external_component_member_completion() {
        use veryl_analyzer::symbol::{DocComment, TbComponentProperty};

        let key = resource_table::insert_str("golden");
        component_manifest_table::insert(key, manifest());

        let token = Token::builtin_text("golden");
        let symbol = Symbol::new(
            &token,
            VerylSymbolKind::TbComponent(TbComponentProperty {
                kind: TbComponentKind::External(key),
                generic_parameters: vec![],
            }),
            &Namespace::new(),
            true,
            DocComment::default(),
        );

        let items = get_member(&symbol);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "load");

        assert!(component_documentation(&symbol).is_some());
    }

    #[test]
    fn component_manifest_markdown() {
        let markdown = crate::hover::manifest_markdown(&manifest());
        assert!(markdown.starts_with("Golden model checker.\n"));
        assert!(markdown.contains("clocked component"));
        assert!(markdown.contains("- `clk`: clock — Sampling clock."));
        assert!(markdown.contains("- `q`: output\n"));
        assert!(markdown.contains("- `XLEN`: u64\n"));
        assert!(markdown.contains("- `load(path: str) -> u64` — Load an ELF file."));
    }

    #[test]
    fn component_manifest_markdown_undeclared_fields() {
        let mut manifest = manifest();
        manifest.kind = None;
        manifest.ports[0].role = None;
        manifest.params[0].optional = true;
        let markdown = crate::hover::manifest_markdown(&manifest);
        assert!(markdown.contains("component kind is not declared"));
        assert!(markdown.contains("- `clk`: input — Sampling clock."));
        assert!(markdown.contains("- `XLEN`: u64 (optional)\n"));
    }
}
