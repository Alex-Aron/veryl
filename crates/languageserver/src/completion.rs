use ropey::Rope;
use std::ops::Range;
use tower_lsp_server::ls_types::{CompletionItem, CompletionItemKind};
use veryl_analyzer::namespace::Namespace;
use veryl_analyzer::symbol::{Symbol, SymbolId, SymbolKind};
use veryl_analyzer::symbol_table;
use veryl_parser::resource_table::PathId;
use veryl_parser::token_range::TokenRange;
use veryl_parser::veryl_token::Token;

pub(crate) fn scope_range(symbol: &Symbol) -> Option<TokenRange> {
    match &symbol.kind {
        SymbolKind::Module(x) if !x.is_proto => Some(x.range),
        SymbolKind::Interface(x) if !x.is_proto => Some(x.range),
        SymbolKind::Package(x) if !x.is_proto => Some(x.range),
        SymbolKind::Function(x) if !x.is_proto => Some(x.range),
        _ => None,
    }
}

pub(crate) fn is_variable(symbol: &Symbol) -> bool {
    matches!(
        symbol.kind,
        SymbolKind::Variable(_) | SymbolKind::Port(_) | SymbolKind::Parameter(_)
    )
}

pub(crate) fn visible_in(symbol: &Symbol, namespace: &Namespace) -> bool {
    namespace.included(&symbol.namespace)
}

/// The last parsed scopes and declarations are used only for completion. A broken
/// edit still clears the live symbols used by analysis and navigation.
pub(crate) struct CompletionSnapshot {
    text: Rope,
    scopes: Vec<(TokenRange, Namespace)>,
    variables: Vec<(Token, Namespace)>,
}

impl CompletionSnapshot {
    pub(crate) fn capture(path: PathId, text: &Rope, ids: Range<usize>) -> Self {
        let mut scopes = Vec::new();
        let mut variables = Vec::new();
        for symbol in ids.filter_map(|id| symbol_table::get_shared(SymbolId(id))) {
            if symbol.token.source != path {
                continue;
            }
            if let Some(range) = scope_range(&symbol) {
                scopes.push((range, symbol.inner_namespace()));
            } else if is_variable(&symbol) {
                variables.push((symbol.token, symbol.namespace.clone()));
            }
        }
        Self {
            text: text.clone(),
            scopes,
            variables,
        }
    }

    pub(crate) fn items(&self, text: &Rope, line: usize, column: usize) -> Vec<CompletionItem> {
        let Some(line_text) = text.get_line(line - 1) else {
            return vec![];
        };
        let column_bytes: usize = line_text.chars().take(column - 1).map(char::len_utf8).sum();
        let cursor = text.line_to_byte(line - 1) + column_bytes;

        let old_len = self.text.len_bytes();
        let new_len = text.len_bytes();
        let prefix = self
            .text
            .bytes()
            .zip(text.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = self
            .text
            .bytes_at(old_len)
            .reversed()
            .zip(text.bytes_at(new_len).reversed())
            .take(old_len.min(new_len) - prefix)
            .take_while(|(a, b)| a == b)
            .count();
        let old_end = old_len - suffix;
        let new_end = new_len - suffix;
        // Treat the difference as a single edit. Anchor an unfinished insertion
        // to the old position and omit declarations the edit could have touched.
        let cursor = if cursor <= prefix {
            cursor
        } else if cursor >= new_end {
            old_end + (cursor - new_end)
        } else {
            prefix
        };
        let unchanged = |token: Token| {
            let start = token.pos as usize;
            start + token.length as usize <= prefix || start >= old_end
        };

        let namespace = self
            .scopes
            .iter()
            .filter(|(range, _)| {
                unchanged(range.beg)
                    && unchanged(range.end)
                    && range.beg.pos as usize <= cursor
                    && cursor < range.end.pos as usize + range.end.length as usize
            })
            .max_by_key(|(_, namespace)| namespace.depth())
            .map(|(_, namespace)| namespace);
        let Some(namespace) = namespace else {
            return vec![];
        };

        self.variables
            .iter()
            .filter(|(token, declared_in)| unchanged(*token) && namespace.included(declared_in))
            .map(|(token, _)| {
                let name = token.text.to_string();
                CompletionItem {
                    label: name.clone(),
                    kind: Some(CompletionItemKind::VARIABLE),
                    insert_text: Some(name),
                    ..Default::default()
                }
            })
            .collect()
    }
}
