use crate::coordinates::byte_range;
use crate::keyword::KEYWORDS;
use crate::semantic_tokens::is_keyword_token;
use ropey::Rope;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use tower_lsp_server::ls_types::Uri as Url;
use tower_lsp_server::ls_types::{PrepareRenameResponse, TextEdit, WorkspaceEdit};
use veryl_analyzer::namespace::Namespace;
use veryl_analyzer::symbol::{
    GenericBoundKind, Symbol, SymbolId, SymbolKind as VerylSymbolKind, Type as VerylType, TypeKind,
};
use veryl_analyzer::symbol_table;
use veryl_parser::Finder;
use veryl_parser::resource_table;
use veryl_parser::veryl_grammar_trait::Veryl;
use veryl_parser::veryl_token::{Token, TokenSource, is_anonymous_text};
use veryl_parser::veryl_walker::VerylWalker;

pub(crate) fn resolve_declaration_symbol(symbol: &Symbol) -> Option<Rc<Symbol>> {
    if let Some(proto) = symbol.proto()
        && proto.id != symbol.id
    {
        return Some(Rc::new(proto));
    }
    match &symbol.kind {
        VerylSymbolKind::ModportVariableMember(m) => symbol_table::get_rc(m.variable),
        VerylSymbolKind::ModportFunctionMember(m) => symbol_table::get_rc(m.function),
        VerylSymbolKind::AliasModule(_)
        | VerylSymbolKind::AliasInterface(_)
        | VerylSymbolKind::AliasPackage(_) => {
            let target = symbol.alias_target(true)?;
            symbol_table::resolve((&target.generic_path(), &symbol.namespace))
                .ok()
                .map(|r| Rc::clone(&r.found))
        }
        _ => symbol_table::get_rc(symbol.id),
    }
}

fn unwrap_user_type(ty: &VerylType, namespace: &Namespace) -> Option<Rc<Symbol>> {
    let TypeKind::UserDefined(ud) = &ty.kind else {
        return None;
    };
    let mut current = ud.symbol.and_then(symbol_table::get_rc).or_else(|| {
        symbol_table::resolve((&ud.path.generic_path(), namespace))
            .ok()
            .map(|r| Rc::clone(&r.found))
    })?;

    for _ in 0..8 {
        match &current.kind {
            VerylSymbolKind::GenericInstance(gi) => {
                current = symbol_table::get_rc(gi.base)?;
            }
            VerylSymbolKind::AliasModule(_)
            | VerylSymbolKind::AliasInterface(_)
            | VerylSymbolKind::AliasPackage(_) => {
                if let Some(target) = current.alias_target(true)
                    && let Ok(r) =
                        symbol_table::resolve((&target.generic_path(), &current.namespace))
                {
                    current = Rc::clone(&r.found);
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    Some(current)
}

pub(crate) fn resolve_type_definition_symbols(symbol: &Symbol) -> Vec<Rc<Symbol>> {
    let resolved = match &symbol.kind {
        VerylSymbolKind::Port(p) => unwrap_user_type(&p.r#type, &symbol.namespace),
        VerylSymbolKind::Variable(v) => unwrap_user_type(&v.r#type, &symbol.namespace),
        VerylSymbolKind::Parameter(p) => unwrap_user_type(&p.r#type, &symbol.namespace),
        VerylSymbolKind::StructMember(m) => unwrap_user_type(&m.r#type, &symbol.namespace),
        VerylSymbolKind::UnionMember(m) => unwrap_user_type(&m.r#type, &symbol.namespace),
        VerylSymbolKind::ModportVariableMember(m) => {
            symbol_table::get_rc(m.variable).and_then(|var| match &var.kind {
                VerylSymbolKind::Variable(v) => unwrap_user_type(&v.r#type, &var.namespace),
                _ => None,
            })
        }
        VerylSymbolKind::Instance(inst) => {
            symbol_table::resolve((&inst.type_name.generic_path(), &symbol.namespace))
                .ok()
                .map(|r| Rc::clone(&r.found))
                .map(|s| {
                    if let VerylSymbolKind::GenericInstance(gi) = &s.kind {
                        symbol_table::get_rc(gi.base).unwrap_or(s)
                    } else {
                        s
                    }
                })
        }
        VerylSymbolKind::TypeDef(td) => td
            .r#type
            .as_ref()
            .and_then(|ty| unwrap_user_type(ty, &symbol.namespace))
            .or_else(|| symbol_table::get_rc(symbol.id)),
        VerylSymbolKind::GenericParameter(gp) => match &gp.bound {
            GenericBoundKind::Inst(path) => {
                symbol_table::resolve((&path.generic_path(), &symbol.namespace))
                    .ok()
                    .map(|r| Rc::clone(&r.found))
            }
            GenericBoundKind::Proto(ty) => unwrap_user_type(ty, &symbol.namespace),
            GenericBoundKind::Type => None,
        },
        VerylSymbolKind::Struct(_)
        | VerylSymbolKind::Union(_)
        | VerylSymbolKind::Enum(_)
        | VerylSymbolKind::Module(_)
        | VerylSymbolKind::Interface(_)
        | VerylSymbolKind::Package(_) => symbol_table::get_rc(symbol.id),
        _ => None,
    };

    resolved.into_iter().collect()
}

pub(crate) fn resolve_implementation_symbols(symbol: &Symbol) -> Vec<Rc<Symbol>> {
    let mut results = Vec::new();
    let mut seen: HashSet<SymbolId> = HashSet::new();
    let mut push_unique = |sym: Rc<Symbol>| {
        if seen.insert(sym.id) {
            results.push(sym);
        }
    };

    match &symbol.kind {
        VerylSymbolKind::Module(m) if m.is_proto => {
            for candidate in symbol_table::get_filtered(|s| {
                matches!(
                    s.kind,
                    VerylSymbolKind::Module(ref cm) if !cm.is_proto
                ) || matches!(s.kind, VerylSymbolKind::AliasModule(ref am) if !am.is_proto)
            }) {
                if candidate.proto().is_some_and(|p| p.id == symbol.id) {
                    push_unique(candidate);
                }
            }
        }
        VerylSymbolKind::Interface(i) if i.is_proto => {
            for candidate in symbol_table::get_filtered(|s| {
                matches!(
                    s.kind,
                    VerylSymbolKind::Interface(ref ci) if !ci.is_proto
                ) || matches!(s.kind, VerylSymbolKind::AliasInterface(ref ai) if !ai.is_proto)
            }) {
                if candidate.proto().is_some_and(|p| p.id == symbol.id) {
                    push_unique(candidate);
                }
            }
        }
        VerylSymbolKind::Package(p) if p.is_proto => {
            for candidate in symbol_table::get_filtered(|s| {
                matches!(
                    s.kind,
                    VerylSymbolKind::Package(ref cp) if !cp.is_proto
                ) || matches!(s.kind, VerylSymbolKind::AliasPackage(ref ap) if !ap.is_proto)
            }) {
                if candidate.proto().is_some_and(|pr| pr.id == symbol.id) {
                    push_unique(candidate);
                }
            }
        }
        VerylSymbolKind::Function(f) if f.is_proto => {
            // Find concrete package/module implementations of the enclosing proto and match member name.
            let parent_proto = symbol.namespace.paths.last().copied();
            for candidate in symbol_table::get_filtered(|s| {
                matches!(s.kind, VerylSymbolKind::Function(ref cf) if !cf.is_proto)
                    && s.token.text == symbol.token.text
            }) {
                if let Some(parent_name) = parent_proto {
                    let owner_matches = symbol_table::get_filtered(|owner| {
                        owner.inner_namespace().paths == candidate.namespace.paths
                            && owner.proto().is_some_and(|p| p.token.text == parent_name)
                    });
                    if !owner_matches.is_empty() {
                        push_unique(candidate);
                    }
                }
            }
        }
        VerylSymbolKind::AliasModule(_)
        | VerylSymbolKind::AliasInterface(_)
        | VerylSymbolKind::AliasPackage(_) => {
            if let Some(target) = symbol.alias_target(true)
                && let Ok(r) = symbol_table::resolve((&target.generic_path(), &symbol.namespace))
            {
                push_unique(Rc::clone(&r.found));
            }
        }
        VerylSymbolKind::ModportVariableMember(m) => {
            if let Some(var) = symbol_table::get_rc(m.variable) {
                push_unique(var);
            }
        }
        VerylSymbolKind::ModportFunctionMember(m) => {
            if let Some(func) = symbol_table::get_rc(m.function) {
                push_unique(func);
            }
        }
        _ => {
            if let Some(sym) = symbol_table::get_rc(symbol.id) {
                push_unique(sym);
            }
        }
    }

    results
}

pub(crate) fn is_valid_veryl_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    if KEYWORDS.contains(&name) {
        return false;
    }
    name != "_"
}

pub(crate) fn can_rename_symbol(symbol: &Symbol, cache_dir: &Path) -> bool {
    if is_anonymous_text(symbol.token.text) || is_keyword_token(symbol.token) {
        return false;
    }
    if matches!(
        symbol.kind,
        VerylSymbolKind::SystemVerilog
            | VerylSymbolKind::SystemFunction(_)
            | VerylSymbolKind::TbComponent(_)
            | VerylSymbolKind::Namespace
            | VerylSymbolKind::PropNamespace
            | VerylSymbolKind::ProjectProperty(_)
            | VerylSymbolKind::EnumMemberMangled
            | VerylSymbolKind::GenericInstance(_)
            | VerylSymbolKind::Embed
    ) {
        return false;
    }
    let TokenSource::File { path, .. } = symbol.token.source else {
        return false;
    };
    let Some(path_buf) = resource_table::get_path_value(path) else {
        return false;
    };
    !path_buf.starts_with(cache_dir)
}

pub(crate) fn prepare_rename_symbol(
    token: Token,
    rope: &Rope,
    symbol: &Symbol,
    cache_dir: &Path,
) -> Option<PrepareRenameResponse> {
    if !can_rename_symbol(symbol, cache_dir)
        || is_keyword_token(token)
        || is_anonymous_text(token.text)
    {
        return None;
    }
    let range = byte_range(rope, token.pos as usize, token.length as usize);
    Some(PrepareRenameResponse::RangeWithPlaceholder {
        range,
        placeholder: token.text.to_string(),
    })
}

pub(crate) fn rename_symbol<'a>(
    symbol: &Symbol,
    references: Option<&[Token]>,
    new_name: &str,
    cache_dir: &Path,
    ast_for_source: impl Fn(&TokenSource) -> Option<&'a Veryl>,
) -> Option<WorkspaceEdit> {
    if !is_valid_veryl_identifier(new_name) || !can_rename_symbol(symbol, cache_dir) {
        return None;
    }

    let old_name = symbol.token.text;
    let old_name_str = old_name.to_string();
    let mut tokens = Vec::new();
    tokens.push(symbol.token);
    if let Some(refs) = references {
        for &tok in refs {
            if tok.text == old_name && !is_keyword_token(tok) {
                tokens.push(tok);
            }
        }
    }
    // Also rename port/param connection sites across instantiations of the parent module/interface.
    if matches!(
        symbol.kind,
        VerylSymbolKind::Port(_) | VerylSymbolKind::Parameter(_)
    ) && let Some(parent_id) = find_enclosing_parent_id(symbol)
    {
        for inst_sym in symbol_table::get_all() {
            let VerylSymbolKind::Instance(inst) = &inst_sym.kind else {
                continue;
            };
            let req = veryl_analyzer::symbol_path::GenericSymbolPathNamespace(
                inst.type_name.clone(),
                inst_sym.namespace.clone(),
            );
            if let Ok(resolved) = symbol_table::resolve(&req)
                && resolved.found.id == parent_id
            {
                for tok in inst
                    .port_connects
                    .keys()
                    .chain(inst.parameter_connects.keys())
                {
                    if tok.text == old_name {
                        tokens.push(*tok);
                    }
                }
            }
        }
    }
    tokens.sort_unstable_by_key(|t| (t.source, t.pos, t.length));
    tokens.dedup_by_key(|t| (t.source, t.pos, t.length));

    let mut ropes: HashMap<TokenSource, Rope> = HashMap::new();
    let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
    let mut seen_edits: HashSet<(Url, u32, u32, u32, u32)> = HashSet::new();

    for tok in tokens {
        let TokenSource::File { path, .. } = tok.source else {
            continue;
        };
        if let Some(path_buf) = resource_table::get_path_value(path)
            && path_buf.starts_with(cache_dir)
        {
            continue;
        }
        let Some(uri) = Url::from_file_path(tok.source.to_string()) else {
            continue;
        };
        let rope = ropes
            .entry(tok.source)
            .or_insert_with(|| Rope::from_str(&tok.source.get_text()));
        let range = byte_range(rope, tok.pos as usize, tok.length as usize);
        let key = (
            uri.clone(),
            range.start.line,
            range.start.character,
            range.end.line,
            range.end.character,
        );
        if !seen_edits.insert(key) {
            continue;
        }

        let mut replacement = new_name.to_string();
        if let Some(veryl) = ast_for_source(&tok.source) {
            let mut finder = Finder::new();
            finder.line = tok.line;
            finder.column = tok.column;
            finder.veryl(veryl);
            if let Some(conn) = finder.inst_connection
                && conn.is_shorthand
            {
                let is_callee_member =
                    matches!(
                        symbol.kind,
                        VerylSymbolKind::Port(_) | VerylSymbolKind::Parameter(_)
                    ) && veryl_analyzer::scope::token_scope(tok.id).is_some_and(|(sc, ctx)| {
                        veryl_analyzer::scope::namespace(sc, &ctx).paths != symbol.namespace.paths
                    });
                replacement = if is_callee_member {
                    format!("{new_name}: {old_name_str}")
                } else {
                    format!("{old_name_str}: {new_name}")
                };
            }
        }

        changes.entry(uri).or_default().push(TextEdit {
            range,
            new_text: replacement,
        });
    }

    for edits in changes.values_mut() {
        edits.sort_by(|a, b| {
            b.range
                .start
                .line
                .cmp(&a.range.start.line)
                .then_with(|| b.range.start.character.cmp(&a.range.start.character))
        });
    }

    Some(WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    })
}

fn find_enclosing_parent_id(symbol: &Symbol) -> Option<SymbolId> {
    symbol_table::get_filtered(|cand| {
        matches!(
            cand.kind,
            VerylSymbolKind::Module(_) | VerylSymbolKind::Interface(_)
        ) && symbol.namespace.paths == cand.inner_namespace().paths
    })
    .into_iter()
    .next()
    .map(|s| s.id)
}
