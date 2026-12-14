use crate::hover::component_documentation;
use ropey::Rope;
use serde_json::json;
use std::ops::Range;
use std::rc::Rc;
use tower_lsp_server::ls_types::{
    CompletionItem, CompletionItemKind, Documentation, InsertTextFormat, MarkupContent, MarkupKind,
};
use veryl_analyzer::namespace::Namespace;
use veryl_analyzer::symbol::{Symbol, SymbolId, SymbolKind as VerylSymbolKind, TypeKind};
use veryl_analyzer::symbol_path::SymbolPath;
use veryl_analyzer::symbol_table;
use veryl_parser::resource_table::{self, PathId};
use veryl_parser::token_range::TokenRange;
use veryl_parser::veryl_grammar_trait::{ForStatement, StatementBlock, StatementBlockItem, Veryl};
use veryl_parser::veryl_token::Token;
use veryl_parser::veryl_walker::VerylWalker;

pub(crate) fn scope_range(symbol: &Symbol) -> Option<TokenRange> {
    match &symbol.kind {
        VerylSymbolKind::Module(x) if !x.is_proto => Some(x.range),
        VerylSymbolKind::Interface(x) if !x.is_proto => Some(x.range),
        VerylSymbolKind::Package(x) if !x.is_proto => Some(x.range),
        VerylSymbolKind::Function(x) if !x.is_proto => Some(x.range),
        _ => None,
    }
}

pub(crate) fn is_variable(symbol: &Symbol) -> bool {
    matches!(
        symbol.kind,
        VerylSymbolKind::Variable(_)
            | VerylSymbolKind::Port(_)
            | VerylSymbolKind::Parameter(_)
            | VerylSymbolKind::Genvar
    )
}

pub(crate) fn visible_in(symbol: &Symbol, namespace: &Namespace) -> bool {
    namespace.included(&symbol.namespace)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionSite {
    Type,
    Inst,
    Import,
    General,
}

pub(crate) fn detect_completion_site(before_cursor: &str) -> CompletionSite {
    let trimmed = before_cursor
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == '$' || c == ':');
    let trimmed = trimmed.trim_end();
    if let Some(last_word) = trimmed
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .rfind(|w| !w.is_empty())
        && last_word == "import"
    {
        return CompletionSite::Import;
    }
    if trimmed.ends_with("->") {
        return CompletionSite::Type;
    }
    if trimmed.ends_with(':') && !trimmed.ends_with("::") {
        let before_colon = trimmed.strip_suffix(':').unwrap_or(trimmed).trim_end();
        let stmt = before_colon
            .rsplit([';', '{', '}', '\n'])
            .next()
            .unwrap_or(before_colon)
            .trim_start();
        if stmt.starts_with("inst ") || stmt.starts_with("inst\t") {
            return CompletionSite::Inst;
        }
        if !stmt.contains('?') {
            return CompletionSite::Type;
        }
    }
    if let Some(last_word) = trimmed
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .rfind(|w| !w.is_empty())
        && last_word == "as"
    {
        return CompletionSite::Type;
    }
    CompletionSite::General
}

/// Extracts a chained receiver before a trailing `.`, e.g.:
/// `arr[idx].hdr.` -> `["arr", "hdr"]`, `pkg::val.sub.` -> `["pkg::val", "sub"]`.
pub(crate) fn extract_dot_receiver_chain(before_dot: &str) -> Vec<String> {
    let bytes = before_dot.as_bytes();
    let mut i = bytes.len();
    let mut segments = Vec::new();

    loop {
        while i > 0 && bytes[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        // Skip trailing `[...]` or `(...)` or `<...>` suffixes before `.`
        loop {
            while i > 0 && bytes[i - 1].is_ascii_whitespace() {
                i -= 1;
            }
            if i == 0 {
                break;
            }
            let close = bytes[i - 1];
            let open = match close {
                b']' => b'[',
                b')' => b'(',
                b'>' => b'<',
                _ => break,
            };
            let mut depth = 1usize;
            i -= 1;
            while i > 0 && depth > 0 {
                i -= 1;
                if bytes[i] == close {
                    depth += 1;
                } else if bytes[i] == open {
                    depth -= 1;
                }
            }
            if depth > 0 {
                return segments;
            }
            // Also strip optional `::` right before `<...>` (e.g. `Foo::<8>`)
            if open == b'<' && i >= 2 && &bytes[i - 2..i] == b"::" {
                i -= 2;
            }
        }

        let end = i;
        while i > 0 {
            let b = bytes[i - 1];
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b == b':' {
                i -= 1;
            } else {
                break;
            }
        }
        if i == end {
            break;
        }
        let seg = before_dot[i..end].trim_matches(':').to_string();
        if seg.is_empty() {
            break;
        }
        segments.push(seg);

        while i > 0 && bytes[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        if i > 0 && bytes[i - 1] == b'.' {
            i -= 1;
            continue;
        }
        break;
    }

    segments.reverse();
    segments
}

/// Extracts a `::`-terminated scoped path before the cursor, e.g. `a::b::` -> `["a", "b"]`.
pub(crate) fn extract_scoped_prefix(before_cursor: &str) -> Option<Vec<String>> {
    let prefix = before_cursor.strip_suffix("::")?;
    let bytes = prefix.as_bytes();
    let mut i = bytes.len();
    let mut segments = Vec::new();
    loop {
        while i > 0 && bytes[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        // Skip generic argument list `::<...>`
        if i > 0 && bytes[i - 1] == b'>' {
            let mut depth = 1usize;
            i -= 1;
            while i > 0 && depth > 0 {
                i -= 1;
                if bytes[i] == b'>' {
                    depth += 1;
                } else if bytes[i] == b'<' {
                    depth -= 1;
                }
            }
            if depth > 0 {
                return None;
            }
            if i >= 2 && &bytes[i - 2..i] == b"::" {
                i -= 2;
            }
        }
        let end = i;
        while i > 0 {
            let b = bytes[i - 1];
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
                i -= 1;
            } else {
                break;
            }
        }
        if i == end {
            break;
        }
        segments.push(prefix[i..end].to_string());
        if i >= 2 && &bytes[i - 2..i] == b"::" {
            i -= 2;
            continue;
        }
        break;
    }
    if segments.is_empty() {
        return None;
    }
    segments.reverse();
    Some(segments)
}

pub(crate) fn resolve_member_chain(
    segments: &[String],
    namespace: Option<&Namespace>,
) -> Option<Rc<Symbol>> {
    let namespace = namespace?;
    let first = segments.first()?;
    let parts: Vec<_> = first
        .split("::")
        .filter(|s| !s.is_empty())
        .map(resource_table::insert_str)
        .collect();
    if parts.is_empty() {
        return None;
    }
    let path = SymbolPath::new(&parts);
    let mut current = Rc::clone(&symbol_table::resolve((&path, namespace)).ok()?.found);

    for seg in &segments[1..] {
        current = unwrap_type_symbol(&current)?;
        let seg_id = resource_table::insert_str(seg);
        let next = match &current.kind {
            VerylSymbolKind::Struct(s) => s
                .members
                .iter()
                .filter_map(|id| symbol_table::get_rc(*id))
                .find(|m| m.token.text == seg_id),
            VerylSymbolKind::Union(u) => u
                .members
                .iter()
                .filter_map(|id| symbol_table::get_rc(*id))
                .find(|m| m.token.text == seg_id),
            VerylSymbolKind::Modport(m) => m
                .members
                .iter()
                .filter_map(|id| symbol_table::get_rc(*id))
                .find(|m| m.token.text == seg_id),
            VerylSymbolKind::Interface(_) | VerylSymbolKind::Module(_) => {
                let ns = current.inner_namespace();
                symbol_table::resolve((&SymbolPath::new(&[seg_id]), &ns))
                    .ok()
                    .map(|r| Rc::clone(&r.found))
            }
            _ => None,
        }?;
        current = next;
    }

    unwrap_type_symbol(&current).or(Some(current))
}

fn unwrap_type_symbol(symbol: &Symbol) -> Option<Rc<Symbol>> {
    let mut current = symbol_table::get_rc(symbol.id)?;
    for _ in 0..8 {
        match &current.kind {
            VerylSymbolKind::Port(p) => {
                if let TypeKind::UserDefined(ud) = &p.r#type.kind {
                    if let Some(id) = ud.symbol {
                        current = symbol_table::get_rc(id)?;
                    } else {
                        current = Rc::clone(
                            &symbol_table::resolve_generic_structural(&ud.path, &current.namespace)
                                .ok()?
                                .found,
                        );
                    }
                } else {
                    return None;
                }
            }
            VerylSymbolKind::Variable(v) => {
                if let TypeKind::UserDefined(ud) = &v.r#type.kind {
                    if let Some(id) = ud.symbol {
                        current = symbol_table::get_rc(id)?;
                    } else {
                        current = Rc::clone(
                            &symbol_table::resolve_generic_structural(&ud.path, &current.namespace)
                                .ok()?
                                .found,
                        );
                    }
                } else {
                    return None;
                }
            }
            VerylSymbolKind::StructMember(m) => {
                if let TypeKind::UserDefined(ud) = &m.r#type.kind {
                    current = symbol_table::get_rc(ud.symbol?)?;
                } else {
                    return None;
                }
            }
            VerylSymbolKind::UnionMember(m) => {
                if let TypeKind::UserDefined(ud) = &m.r#type.kind {
                    current = symbol_table::get_rc(ud.symbol?)?;
                } else {
                    return None;
                }
            }
            VerylSymbolKind::ModportVariableMember(m) => {
                current = symbol_table::get_rc(m.variable)?;
            }
            VerylSymbolKind::Instance(inst) => {
                current = Rc::clone(
                    &symbol_table::resolve_generic_structural(&inst.type_name, &current.namespace)
                        .ok()?
                        .found,
                );
            }
            VerylSymbolKind::GenericInstance(gi) => {
                current = symbol_table::get_rc(gi.base)?;
            }
            VerylSymbolKind::TypeDef(td) => {
                let ty = td.r#type.as_ref()?;
                let (_, resolved) = ty.trace_user_defined(Some(&current.namespace))?;
                current = Rc::new(resolved?);
            }
            _ => return Some(current),
        }
    }
    None
}

pub(crate) fn completion_scoped(
    segments: &[String],
    namespace: Option<&Namespace>,
) -> Vec<CompletionItem> {
    let mut parts: Vec<_> = segments
        .iter()
        .map(|s| resource_table::insert_str(s))
        .collect();
    if parts.is_empty() {
        return vec![];
    }
    let resolved = namespace
        .and_then(|ns| {
            let path = SymbolPath::new(&parts);
            symbol_table::resolve((&path, ns))
                .ok()
                .map(|r| Rc::clone(&r.found))
        })
        .or_else(|| {
            let path = SymbolPath::new(&parts);
            symbol_table::resolve((&path, &Namespace::new()))
                .ok()
                .map(|r| Rc::clone(&r.found))
        });

    let Some(mut target) = resolved else {
        // Check if `segments` matches a namespace prefix (like `$std`, `$tb`, `$comp`, or a project).
        let mut ns = Namespace::new();
        for p in parts.drain(..) {
            ns.push(p);
        }
        return symbols_in_namespace(&ns);
    };

    if let VerylSymbolKind::AliasPackage(ap) = &target.kind
        && let Ok(r) = symbol_table::resolve((&ap.target.generic_path(), &target.namespace))
    {
        target = Rc::clone(&r.found);
    } else if let VerylSymbolKind::GenericInstance(gi) = &target.kind
        && let Some(base) = symbol_table::get_rc(gi.base)
    {
        target = base;
    }

    match &target.kind {
        VerylSymbolKind::Enum(e) => e
            .members
            .iter()
            .filter_map(|id| symbol_table::get_rc(*id))
            .map(|sym| symbol_to_scoped_item(&sym))
            .collect(),
        _ => symbols_in_namespace(&target.inner_namespace()),
    }
}

fn symbols_in_namespace(target_ns: &Namespace) -> Vec<CompletionItem> {
    symbol_table::get_filtered(|sym| {
        sym.namespace.paths == target_ns.paths
            && !matches!(sym.kind, VerylSymbolKind::EnumMemberMangled)
    })
    .into_iter()
    .map(|sym| symbol_to_scoped_item(&sym))
    .collect()
}

fn symbol_to_scoped_item(symbol: &Symbol) -> CompletionItem {
    let label = symbol.token.text.to_string();
    let kind = match &symbol.kind {
        VerylSymbolKind::Module(_) | VerylSymbolKind::AliasModule(_) => {
            Some(CompletionItemKind::CLASS)
        }
        VerylSymbolKind::Interface(_)
        | VerylSymbolKind::AliasInterface(_)
        | VerylSymbolKind::Modport(_) => Some(CompletionItemKind::INTERFACE),
        VerylSymbolKind::Package(_) | VerylSymbolKind::AliasPackage(_) => {
            Some(CompletionItemKind::MODULE)
        }
        VerylSymbolKind::Function(_) | VerylSymbolKind::SystemFunction(_) => {
            Some(CompletionItemKind::FUNCTION)
        }
        VerylSymbolKind::Struct(_) | VerylSymbolKind::Union(_) => Some(CompletionItemKind::STRUCT),
        VerylSymbolKind::StructMember(_) | VerylSymbolKind::UnionMember(_) => {
            Some(CompletionItemKind::FIELD)
        }
        VerylSymbolKind::Enum(_) => Some(CompletionItemKind::ENUM),
        VerylSymbolKind::EnumMember(_) => Some(CompletionItemKind::ENUM_MEMBER),
        VerylSymbolKind::Parameter(_) | VerylSymbolKind::GenericConst(_) => {
            Some(CompletionItemKind::CONSTANT)
        }
        VerylSymbolKind::TypeDef(_) | VerylSymbolKind::GenericParameter(_) => {
            Some(CompletionItemKind::TYPE_PARAMETER)
        }
        VerylSymbolKind::TbComponent(_) => Some(CompletionItemKind::CLASS),
        _ => Some(CompletionItemKind::VARIABLE),
    };
    let insert_text = match &symbol.kind {
        VerylSymbolKind::Package(x) if !x.is_proto => format!("{label}::"),
        _ => label.clone(),
    };
    CompletionItem {
        label,
        kind,
        detail: Some(format!("{}", symbol.kind)),
        insert_text: Some(insert_text),
        data: Some(json!({ "symbolId": symbol.id.0 })),
        ..Default::default()
    }
}

pub(crate) fn site_allows_symbol(site: CompletionSite, kind: &VerylSymbolKind) -> bool {
    match site {
        CompletionSite::Type => match kind {
            VerylSymbolKind::Struct(_)
            | VerylSymbolKind::Union(_)
            | VerylSymbolKind::Enum(_)
            | VerylSymbolKind::TypeDef(_)
            | VerylSymbolKind::Interface(_)
            | VerylSymbolKind::AliasInterface(_)
            | VerylSymbolKind::Modport(_)
            | VerylSymbolKind::Package(_)
            | VerylSymbolKind::AliasPackage(_)
            | VerylSymbolKind::GenericParameter(_)
            | VerylSymbolKind::Namespace => true,
            VerylSymbolKind::Parameter(p) => matches!(p.r#type.kind, TypeKind::Type),
            _ => false,
        },
        CompletionSite::Inst => matches!(
            kind,
            VerylSymbolKind::Module(_)
                | VerylSymbolKind::AliasModule(_)
                | VerylSymbolKind::Interface(_)
                | VerylSymbolKind::AliasInterface(_)
                | VerylSymbolKind::Package(_)
                | VerylSymbolKind::AliasPackage(_)
                | VerylSymbolKind::TbComponent(_)
                | VerylSymbolKind::GenericParameter(_)
                | VerylSymbolKind::Namespace
        ),
        CompletionSite::Import => matches!(
            kind,
            VerylSymbolKind::Package(_)
                | VerylSymbolKind::AliasPackage(_)
                | VerylSymbolKind::Namespace
        ),
        CompletionSite::General => true,
    }
}

pub(crate) fn site_allows_keyword(site: CompletionSite, keyword: &str) -> bool {
    match site {
        CompletionSite::Type => matches!(
            keyword,
            "logic"
                | "bit"
                | "clock"
                | "clock_posedge"
                | "clock_negedge"
                | "reset"
                | "reset_async_high"
                | "reset_async_low"
                | "reset_sync_high"
                | "reset_sync_low"
                | "signed"
                | "tri"
                | "input"
                | "output"
                | "inout"
                | "modport"
                | "import"
                | "type"
                | "string"
                | "bbool"
                | "lbool"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "p8"
                | "p16"
                | "p32"
                | "p64"
                | "f32"
                | "f64"
        ),
        CompletionSite::Inst | CompletionSite::Import => false,
        CompletionSite::General => true,
    }
}

pub(crate) fn format_module_inst_text(
    prefix: &str,
    name: &str,
    ports: &[veryl_analyzer::symbol::Port],
    snippet: bool,
) -> (String, Option<InsertTextFormat>) {
    if snippet {
        if ports.is_empty() {
            (
                format!("{prefix}{name} ();$0"),
                Some(InsertTextFormat::SNIPPET),
            )
        } else {
            let placeholders: Vec<_> = ports
                .iter()
                .enumerate()
                .map(|(i, p)| format!("${{{}:{}}}", i + 1, p.name()))
                .collect();
            (
                format!("{prefix}{name} ({});$0", placeholders.join(", ")),
                Some(InsertTextFormat::SNIPPET),
            )
        }
    } else {
        let mut list = String::new();
        for port in ports {
            list.push_str(&format!("{}, ", port.name()));
        }
        (format!("{prefix}{name} ({list});"), None)
    }
}

pub(crate) fn resolve_completion_item(mut item: CompletionItem) -> CompletionItem {
    if item.documentation.is_some() {
        return item;
    }
    if let Some(id) = item
        .data
        .as_ref()
        .and_then(|d| d.get("symbolId"))
        .and_then(|v| v.as_u64())
        && let Some(symbol) = symbol_table::get_rc(SymbolId(id as usize))
    {
        if !symbol.doc_comment.is_empty() {
            item.documentation = Some(Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: symbol.doc_comment.format(false),
            }));
        } else {
            item.documentation = component_documentation(&symbol);
        }
    }
    item
}

/// The last parsed scopes and declarations are used only for completion. A broken
/// edit still clears the live symbols used by analysis and navigation.
pub(crate) struct CompletionSnapshot {
    text: Rope,
    scopes: Vec<(TokenRange, Namespace)>,
    symbols: Vec<SnapshotSymbol>,
}

struct SnapshotSymbol {
    token: Token,
    namespace: Namespace,
    item: CompletionItem,
    variable: bool,
    fields: Option<Namespace>,
}

// Anonymous statement scopes have no container symbol. Keep the analyzer's
// namespace for each block with locals, using only its direct declarations.
struct BlockScopes<'a>(&'a mut Vec<(TokenRange, Namespace)>);

impl VerylWalker for BlockScopes<'_> {
    fn statement_block(&mut self, block: &StatementBlock) {
        let items: Vec<&StatementBlockItem> = block.into();
        let namespace = items.iter().find_map(|item| {
            let identifier = match item {
                StatementBlockItem::LetStatement(x) => &x.let_statement.identifier,
                StatementBlockItem::VarDeclaration(x) => &x.var_declaration.identifier,
                StatementBlockItem::ConstDeclaration(x) => &x.const_declaration.identifier,
                _ => return None,
            };
            Namespace::from_token(identifier.identifier_token.token)
        });
        if let Some(namespace) = namespace {
            self.0.push((block.into(), namespace));
        }
        for item in items {
            self.statement_block_item(item);
        }
    }

    fn for_statement(&mut self, stmt: &ForStatement) {
        if let Some(namespace) = Namespace::from_token(stmt.identifier.identifier_token.token) {
            self.0.push((stmt.into(), namespace));
        }
        self.statement_block(&stmt.statement_block);
    }
}

impl CompletionSnapshot {
    pub(crate) fn capture(path: PathId, text: &Rope, syntax: &Veryl, ids: Range<usize>) -> Self {
        let mut scopes = Vec::new();
        let mut symbols = Vec::new();
        for symbol in ids.filter_map(|id| symbol_table::get_shared(SymbolId(id))) {
            if symbol.token.source != path {
                continue;
            }
            if !matches!(
                symbol.kind,
                VerylSymbolKind::EnumMemberMangled | VerylSymbolKind::GenericInstance(_)
            ) {
                // A trailing dot invalidates the parse and removes the live receiver.
                // Save the field namespace while the resolved type is still available.
                let fields = symbol
                    .kind
                    .get_type()
                    .filter(|ty| matches!(ty.kind, TypeKind::UserDefined(_)))
                    .and_then(|_| unwrap_type_symbol(&symbol))
                    .filter(|ty| {
                        matches!(
                            ty.kind,
                            VerylSymbolKind::Struct(_) | VerylSymbolKind::Union(_)
                        )
                    })
                    .map(|ty| ty.inner_namespace());
                symbols.push(SnapshotSymbol {
                    token: symbol.token,
                    namespace: symbol.namespace.clone(),
                    item: symbol_to_scoped_item(&symbol),
                    variable: is_variable(&symbol),
                    fields,
                });
            }
            if let Some(range) = scope_range(&symbol) {
                scopes.push((range, symbol.inner_namespace()));
            }
        }
        BlockScopes(&mut scopes).veryl(syntax);
        Self {
            text: text.clone(),
            scopes,
            symbols,
        }
    }

    fn edit_window(
        &self,
        text: &Rope,
        line: usize,
        column: usize,
    ) -> Option<(usize, usize, usize)> {
        let line_text = text.get_line(line - 1)?;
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
        let mapped_cursor = if cursor <= prefix {
            cursor
        } else if cursor >= new_end {
            old_end + (cursor - new_end)
        } else {
            prefix
        };
        Some((prefix, old_end, mapped_cursor))
    }

    fn unchanged_in_window(token: Token, prefix: usize, old_end: usize) -> bool {
        let start = token.pos as usize;
        start + token.length as usize <= prefix || start >= old_end
    }

    pub(crate) fn namespace_at(
        &self,
        text: &Rope,
        line: usize,
        column: usize,
    ) -> Option<Namespace> {
        let (prefix, old_end, cursor) = self.edit_window(text, line, column)?;
        self.scope_at(prefix, old_end, cursor).cloned()
    }

    fn scope_at(&self, prefix: usize, old_end: usize, cursor: usize) -> Option<&Namespace> {
        self.scopes
            .iter()
            .filter(|(range, _)| {
                Self::unchanged_in_window(range.beg, prefix, old_end)
                    && Self::unchanged_in_window(range.end, prefix, old_end)
                    && range.beg.pos as usize <= cursor
                    && cursor < range.end.pos as usize + range.end.length as usize
            })
            .max_by_key(|(_, namespace)| namespace.depth())
            .map(|(_, namespace)| namespace)
    }

    pub(crate) fn scoped_items(&self, segments: &[String]) -> Vec<CompletionItem> {
        let target: Vec<_> = segments
            .iter()
            .map(|s| resource_table::insert_str(s))
            .collect();
        if target.is_empty() {
            return Vec::new();
        }
        self.symbols
            .iter()
            .filter(|s| s.namespace.paths.ends_with(&target))
            .map(|s| s.item.clone())
            .collect()
    }

    pub(crate) fn member_items(
        &self,
        segments: &[String],
        text: &Rope,
        line: usize,
        column: usize,
    ) -> Option<Vec<CompletionItem>> {
        let (first, rest) = segments.split_first()?;
        let (prefix, old_end, cursor) = self.edit_window(text, line, column)?;
        let scope = self.scope_at(prefix, old_end, cursor)?;
        let unchanged = |s: &&SnapshotSymbol| Self::unchanged_in_window(s.token, prefix, old_end);
        let receiver = self
            .symbols
            .iter()
            .filter(unchanged)
            .filter(|s| s.variable && s.item.label == *first && scope.included(&s.namespace))
            .max_by_key(|s| s.namespace.depth())?;
        let mut fields = receiver.fields.as_ref()?;
        for segment in rest {
            fields = self
                .symbols
                .iter()
                .filter(unchanged)
                .find(|s| s.item.label == *segment && fields.matched(&s.namespace))?
                .fields
                .as_ref()?;
        }
        let mut items: Vec<_> = self
            .symbols
            .iter()
            .filter(unchanged)
            .filter(|s| {
                fields.matched(&s.namespace) && s.item.kind == Some(CompletionItemKind::FIELD)
            })
            .map(|s| s.item.clone())
            .collect();
        if items.is_empty() {
            // A type declared in another document may still be live.
            items = symbols_in_namespace(fields);
            items.retain(|item| item.kind == Some(CompletionItemKind::FIELD));
        }
        Some(items)
    }

    pub(crate) fn items(&self, text: &Rope, line: usize, column: usize) -> Vec<CompletionItem> {
        let Some((prefix, old_end, cursor)) = self.edit_window(text, line, column) else {
            return vec![];
        };
        let Some(namespace) = self.scope_at(prefix, old_end, cursor) else {
            return vec![];
        };

        self.symbols
            .iter()
            .filter(|s| {
                s.variable
                    && Self::unchanged_in_window(s.token, prefix, old_end)
                    && namespace.included(&s.namespace)
            })
            .map(|s| {
                let name = s.item.label.clone();
                CompletionItem {
                    label: name.clone(),
                    kind: Some(CompletionItemKind::VARIABLE),
                    sort_text: Some(format!("0_{name}")),
                    insert_text: Some(name),
                    ..Default::default()
                }
            })
            .collect()
    }
}
