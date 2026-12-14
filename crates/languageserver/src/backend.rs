use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::server::{Capability, MsgToServer, Server, ServerConfigItem, semantic_legend};
use async_channel::{Sender, unbounded};
use serde_json::Value;
use tokio::sync::oneshot;
use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::Uri as Url;
use tower_lsp_server::ls_types::request::{
    GotoDeclarationParams, GotoDeclarationResponse, GotoImplementationParams,
    GotoImplementationResponse, GotoTypeDefinitionParams, GotoTypeDefinitionResponse,
};
use tower_lsp_server::ls_types::*;
use tower_lsp_server::{Client, LanguageServer};

const COMPLETION_TRIGGER: &[&str] = &["<", ">", "=", "!", ".", ":"];

#[derive(Debug)]
pub struct Backend {
    client: Client,
    snd: Sender<MsgToServer>,
    register_file_watcher: AtomicBool,
}

impl Backend {
    pub fn new(client: Client) -> Self {
        let (tx_to, rx_to) = unbounded();
        let mut server = Server::new(client.clone(), rx_to);

        let builder = std::thread::Builder::new().stack_size(16 * 1024 * 1024);
        let _ = builder.spawn(move || server.serve());

        Self {
            client,
            snd: tx_to,
            register_file_watcher: AtomicBool::new(false),
        }
    }

    async fn send(&self, msg: MsgToServer) {
        if let Err(x) = self.snd.send(msg).await {
            self.client.log_message(MessageType::ERROR, x).await;
        }
    }

    async fn request<T>(&self, build: impl FnOnce(oneshot::Sender<T>) -> MsgToServer) -> Option<T> {
        let (tx, rx) = oneshot::channel();
        self.send(build(tx)).await;
        match rx.await {
            Ok(x) => Some(x),
            Err(x) => {
                self.client.log_message(MessageType::ERROR, x).await;
                None
            }
        }
    }
}

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let register_file_watcher = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.did_change_watched_files.as_ref())
            .and_then(|files| files.dynamic_registration)
            .unwrap_or(false);
        self.register_file_watcher
            .store(register_file_watcher, Ordering::Relaxed);
        let capability: Capability = params.capabilities.into();
        self.send(MsgToServer::Initialize { capability }).await;

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::INCREMENTAL),
                        ..Default::default()
                    },
                )),
                workspace: Some(WorkspaceServerCapabilities {
                    workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(OneOf::Left(true)),
                    }),
                    file_operations: Some(WorkspaceFileOperationsServerCapabilities {
                        did_create: None,
                        will_create: None,
                        did_rename: Some(FileOperationRegistrationOptions {
                            filters: vec![FileOperationFilter {
                                scheme: Some("file".to_string()),
                                pattern: FileOperationPattern {
                                    glob: "**/*.veryl".to_string(),
                                    matches: Some(FileOperationPatternKind::File),
                                    options: None,
                                },
                            }],
                        }),
                        will_rename: None,
                        did_delete: None,
                        will_delete: Some(FileOperationRegistrationOptions {
                            filters: vec![FileOperationFilter {
                                scheme: Some("file".to_string()),
                                pattern: FileOperationPattern {
                                    glob: "**/*.veryl".to_string(),
                                    matches: Some(FileOperationPatternKind::File),
                                    options: None,
                                },
                            }],
                        }),
                    }),
                }),
                declaration_provider: Some(DeclarationCapability::Simple(true)),
                definition_provider: Some(OneOf::Left(true)),
                type_definition_provider: Some(TypeDefinitionProviderCapability::Simple(true)),
                implementation_provider: Some(ImplementationProviderCapability::Simple(true)),
                document_highlight_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                document_formatting_provider: Some(OneOf::Left(true)),
                document_range_formatting_provider: Some(OneOf::Left(true)),
                code_action_provider: Some(CodeActionProviderCapability::Options(
                    CodeActionOptions {
                        code_action_kinds: Some(vec![
                            CodeActionKind::QUICKFIX,
                            CodeActionKind::REFACTOR,
                        ]),
                        ..Default::default()
                    },
                )),
                signature_help_provider: Some(SignatureHelpOptions {
                    trigger_characters: Some(vec!["(".into(), ",".into()]),
                    retrigger_characters: Some(vec![",".into(), ":".into()]),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                }),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                })),
                folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
                selection_range_provider: Some(SelectionRangeProviderCapability::Simple(true)),
                document_link_provider: Some(DocumentLinkOptions {
                    resolve_provider: Some(false),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                }),
                inlay_hint_provider: Some(OneOf::Right(InlayHintServerCapabilities::Options(
                    InlayHintOptions {
                        work_done_progress_options: WorkDoneProgressOptions::default(),
                        resolve_provider: Some(true),
                    },
                ))),
                call_hierarchy_provider: Some(CallHierarchyServerCapability::Simple(true)),
                code_lens_provider: Some(CodeLensOptions {
                    resolve_provider: Some(true),
                }),
                workspace_symbol_provider: Some(OneOf::Right(WorkspaceSymbolOptions {
                    resolve_provider: Some(true),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                })),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                references_provider: Some(OneOf::Left(true)),
                semantic_tokens_provider: Some(
                    SemanticTokensServerCapabilities::SemanticTokensOptions(
                        SemanticTokensOptions {
                            work_done_progress_options: WorkDoneProgressOptions {
                                work_done_progress: Some(false),
                            },
                            legend: SemanticTokensLegend {
                                token_types: semantic_legend::get_token_types(),
                                token_modifiers: semantic_legend::get_token_modifiers(),
                            },
                            range: Some(true),
                            full: Some(SemanticTokensFullOptions::Delta { delta: Some(false) }),
                        },
                    ),
                ),
                completion_provider: Some(CompletionOptions {
                    resolve_provider: Some(true),
                    trigger_characters: Some(
                        COMPLETION_TRIGGER.iter().map(|x| x.to_string()).collect(),
                    ),
                    all_commit_characters: None,
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                    completion_item: None,
                }),
                ..ServerCapabilities::default()
            },
            server_info: Some(ServerInfo {
                name: String::from("veryl-ls"),
                version: Some(String::from(env!("CARGO_PKG_VERSION"))),
            }),
            offset_encoding: None,
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "server initialized!")
            .await;
        if self.register_file_watcher.load(Ordering::Relaxed) {
            let options = DidChangeWatchedFilesRegistrationOptions {
                watchers: vec![
                    FileSystemWatcher {
                        glob_pattern: GlobPattern::String("**/*.veryl".into()),
                        kind: None,
                    },
                    FileSystemWatcher {
                        glob_pattern: GlobPattern::String("**/Veryl.toml".into()),
                        kind: None,
                    },
                    FileSystemWatcher {
                        glob_pattern: GlobPattern::String("**/Veryl.lock".into()),
                        kind: None,
                    },
                ],
            };
            let _ = self
                .client
                .register_capability(vec![Registration {
                    id: "veryl-source-files".into(),
                    method: "workspace/didChangeWatchedFiles".into(),
                    register_options: Some(serde_json::to_value(options).unwrap()),
                }])
                .await;
        }
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        self.client.log_message(MessageType::INFO, "did_open").await;

        let url = params.text_document.uri;
        let text = params.text_document.text;
        let version = params.text_document.version;

        self.send(MsgToServer::DidOpen { url, text, version }).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        self.client
            .log_message(MessageType::INFO, "did_change")
            .await;

        let url = params.text_document.uri;
        let changes = params.content_changes;
        let version = params.text_document.version;

        self.send(MsgToServer::DidChange {
            url,
            changes,
            version,
        })
        .await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.send(MsgToServer::DidClose {
            url: params.text_document.uri,
        })
        .await;
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let urls = params
            .changes
            .into_iter()
            .map(|change| change.uri)
            .collect();
        self.send(MsgToServer::DiskSourcesChanged(urls)).await;
    }

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        self.send(MsgToServer::DidChangeWorkspaceFolders {
            added: params.event.added,
            removed: params.event.removed,
        })
        .await;
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        if let Value::Object(x) = params.settings
            && let Some(x) = x.get("veryl-ls")
            && let Some(Value::Bool(x)) = x.get("useOperatorCompletion")
        {
            let x = ServerConfigItem::UseOperatorCompletion(*x);
            self.send(MsgToServer::DidChangeConfiguration(x)).await;
        }
    }

    async fn did_rename_files(&self, params: RenameFilesParams) {
        let urls = params
            .files
            .into_iter()
            .flat_map(|file| [file.old_uri, file.new_uri])
            .filter_map(|uri| Url::from_str(&uri).ok())
            .collect();
        self.send(MsgToServer::DiskSourcesChanged(urls)).await;
    }

    async fn will_delete_files(&self, params: DeleteFilesParams) -> Result<Option<WorkspaceEdit>> {
        self.client
            .log_message(MessageType::INFO, "will_delete_files")
            .await;

        for file in params.files {
            if let Ok(url) = Url::from_str(file.uri.as_str()) {
                self.send(MsgToServer::WillDeleteFile { url }).await;
            }
        }
        Ok(None)
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let url = params.text_document_position.text_document.uri;
        let line = params.text_document_position.position.line as usize + 1;
        let column = params.text_document_position.position.character as usize + 1;
        let context = params.context;

        Ok(self
            .request(|reply| MsgToServer::Completion {
                url,
                line,
                column,
                context,
                reply,
            })
            .await
            .flatten())
    }

    async fn completion_resolve(&self, params: CompletionItem) -> Result<CompletionItem> {
        Ok(self
            .request(|reply| MsgToServer::CompletionResolve {
                item: Box::new(params.clone()),
                reply,
            })
            .await
            .unwrap_or(params))
    }

    async fn goto_declaration(
        &self,
        params: GotoDeclarationParams,
    ) -> Result<Option<GotoDeclarationResponse>> {
        let url = params.text_document_position_params.text_document.uri;
        let line = params.text_document_position_params.position.line as usize + 1;
        let column = params.text_document_position_params.position.character as usize + 1;

        Ok(self
            .request(|reply| MsgToServer::GotoDeclaration {
                url,
                line,
                column,
                reply,
            })
            .await
            .flatten())
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let url = params.text_document_position_params.text_document.uri;
        let line = params.text_document_position_params.position.line as usize + 1;
        let column = params.text_document_position_params.position.character as usize + 1;

        Ok(self
            .request(|reply| MsgToServer::GotoDefinition {
                url,
                line,
                column,
                reply,
            })
            .await
            .flatten())
    }

    async fn goto_type_definition(
        &self,
        params: GotoTypeDefinitionParams,
    ) -> Result<Option<GotoTypeDefinitionResponse>> {
        let url = params.text_document_position_params.text_document.uri;
        let line = params.text_document_position_params.position.line as usize + 1;
        let column = params.text_document_position_params.position.character as usize + 1;

        Ok(self
            .request(|reply| MsgToServer::GotoTypeDefinition {
                url,
                line,
                column,
                reply,
            })
            .await
            .flatten())
    }

    async fn goto_implementation(
        &self,
        params: GotoImplementationParams,
    ) -> Result<Option<GotoImplementationResponse>> {
        let url = params.text_document_position_params.text_document.uri;
        let line = params.text_document_position_params.position.line as usize + 1;
        let column = params.text_document_position_params.position.character as usize + 1;

        Ok(self
            .request(|reply| MsgToServer::GotoImplementation {
                url,
                line,
                column,
                reply,
            })
            .await
            .flatten())
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let url = params.text_document.uri;

        Ok(self
            .request(|reply| MsgToServer::DocumentSymbol { url, reply })
            .await
            .flatten())
    }

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let url = params.text_document_position_params.text_document.uri;
        let line = params.text_document_position_params.position.line as usize + 1;
        let column = params.text_document_position_params.position.character as usize + 1;

        Ok(self
            .request(|reply| MsgToServer::DocumentHighlight {
                url,
                line,
                column,
                reply,
            })
            .await
            .flatten())
    }

    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<WorkspaceSymbolResponse>> {
        let query = params.query;

        Ok(self
            .request(|reply| MsgToServer::Symbol { query, reply })
            .await
            .flatten())
    }

    async fn symbol_resolve(&self, params: WorkspaceSymbol) -> Result<WorkspaceSymbol> {
        Ok(self
            .request(|reply| MsgToServer::SymbolResolve {
                symbol: params.clone(),
                reply,
            })
            .await
            .unwrap_or(params))
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let url = params.text_document_position_params.text_document.uri;
        let line = params.text_document_position_params.position.line as usize + 1;
        let column = params.text_document_position_params.position.character as usize + 1;

        Ok(self
            .request(|reply| MsgToServer::Hover {
                url,
                line,
                column,
                reply,
            })
            .await
            .flatten())
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let url = params.text_document_position.text_document.uri;
        let line = params.text_document_position.position.line as usize + 1;
        let column = params.text_document_position.position.character as usize + 1;
        let include_declaration = params.context.include_declaration;

        Ok(self
            .request(|reply| MsgToServer::References {
                url,
                line,
                column,
                include_declaration,
                reply,
            })
            .await)
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let url = params.text_document.uri;

        Ok(self
            .request(|reply| MsgToServer::SemanticTokens { url, reply })
            .await
            .flatten())
    }

    async fn semantic_tokens_range(
        &self,
        params: SemanticTokensRangeParams,
    ) -> Result<Option<SemanticTokensRangeResult>> {
        let url = params.text_document.uri;
        let range = params.range;

        Ok(self
            .request(|reply| MsgToServer::SemanticTokensRange { url, range, reply })
            .await
            .flatten())
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let url = params.text_document.uri;

        Ok(self
            .request(|reply| MsgToServer::Formatting { url, reply })
            .await
            .flatten())
    }

    async fn range_formatting(
        &self,
        params: DocumentRangeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        let url = params.text_document.uri;
        let range = params.range;

        Ok(self
            .request(|reply| MsgToServer::RangeFormatting { url, range, reply })
            .await
            .flatten())
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let url = params.text_document.uri;
        let line = params.position.line as usize + 1;
        let column = params.position.character as usize + 1;

        Ok(self
            .request(|reply| MsgToServer::PrepareRename {
                url,
                line,
                column,
                reply,
            })
            .await
            .flatten())
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let url = params.text_document_position.text_document.uri;
        let line = params.text_document_position.position.line as usize + 1;
        let column = params.text_document_position.position.character as usize + 1;
        let new_name = params.new_name;

        match self
            .request(|reply| MsgToServer::Rename {
                url,
                line,
                column,
                new_name,
                reply,
            })
            .await
        {
            Some(Ok(edit)) => Ok(edit),
            Some(Err(msg)) => Err(tower_lsp_server::jsonrpc::Error::invalid_params(msg)),
            None => Ok(None),
        }
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let url = params.text_document.uri;
        let range = params.range;
        let diagnostics = params.context.diagnostics;

        Ok(self
            .request(|reply| MsgToServer::CodeAction {
                url,
                range,
                diagnostics,
                reply,
            })
            .await
            .flatten())
    }

    async fn signature_help(&self, params: SignatureHelpParams) -> Result<Option<SignatureHelp>> {
        let url = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        Ok(self
            .request(|reply| MsgToServer::SignatureHelp {
                url,
                position,
                reply,
            })
            .await
            .flatten())
    }

    async fn folding_range(&self, params: FoldingRangeParams) -> Result<Option<Vec<FoldingRange>>> {
        let url = params.text_document.uri;

        Ok(self
            .request(|reply| MsgToServer::FoldingRange { url, reply })
            .await
            .flatten())
    }

    async fn selection_range(
        &self,
        params: SelectionRangeParams,
    ) -> Result<Option<Vec<SelectionRange>>> {
        let url = params.text_document.uri;
        let positions = params.positions;

        Ok(self
            .request(|reply| MsgToServer::SelectionRange {
                url,
                positions,
                reply,
            })
            .await
            .flatten())
    }

    async fn document_link(&self, params: DocumentLinkParams) -> Result<Option<Vec<DocumentLink>>> {
        let url = params.text_document.uri;

        Ok(self
            .request(|reply| MsgToServer::DocumentLink { url, reply })
            .await
            .flatten())
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        let url = params.text_document.uri;
        let range = params.range;

        Ok(self
            .request(|reply| MsgToServer::InlayHint { url, range, reply })
            .await
            .flatten())
    }

    async fn inlay_hint_resolve(&self, params: InlayHint) -> Result<InlayHint> {
        Ok(self
            .request(|reply| MsgToServer::InlayHintResolve {
                hint: params.clone(),
                reply,
            })
            .await
            .unwrap_or(params))
    }

    async fn prepare_call_hierarchy(
        &self,
        params: CallHierarchyPrepareParams,
    ) -> Result<Option<Vec<CallHierarchyItem>>> {
        let url = params.text_document_position_params.text_document.uri;
        let line = params.text_document_position_params.position.line as usize + 1;
        let column = params.text_document_position_params.position.character as usize + 1;

        Ok(self
            .request(|reply| MsgToServer::PrepareCallHierarchy {
                url,
                line,
                column,
                reply,
            })
            .await
            .flatten())
    }

    async fn incoming_calls(
        &self,
        params: CallHierarchyIncomingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyIncomingCall>>> {
        Ok(self
            .request(|reply| MsgToServer::IncomingCalls {
                item: params.item,
                reply,
            })
            .await
            .flatten())
    }

    async fn outgoing_calls(
        &self,
        params: CallHierarchyOutgoingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyOutgoingCall>>> {
        Ok(self
            .request(|reply| MsgToServer::OutgoingCalls {
                item: params.item,
                reply,
            })
            .await
            .flatten())
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        let url = params.text_document.uri;

        Ok(self
            .request(|reply| MsgToServer::CodeLens { url, reply })
            .await
            .flatten())
    }

    async fn code_lens_resolve(&self, params: CodeLens) -> Result<CodeLens> {
        Ok(self
            .request(|reply| MsgToServer::CodeLensResolve {
                lens: params.clone(),
                reply,
            })
            .await
            .unwrap_or(params))
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }
}
