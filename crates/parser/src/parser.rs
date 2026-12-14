use crate::parser_error::ParserError;
use crate::resource_table::{self, PathId};
use crate::text_table::{self, TextInfo};
use crate::veryl_grammar::VerylGrammar;
use crate::veryl_grammar_trait::Veryl;
use crate::veryl_parser::parse;
use anyhow::anyhow;
use std::path::Path;

const MAX_RECOVERY_STEPS: usize = 16;

#[derive(Debug)]
pub struct Parser {
    pub veryl: Veryl,
}

/// Output of error-tolerant parsing for interactive language-server analysis.
#[derive(Debug)]
pub struct TolerantParseOutput {
    pub parser: Option<Parser>,
    pub errors: Vec<ParserError>,
}

fn prepare_text<T: AsRef<Path>>(input: &str, file: &T) -> (PathId, TextInfo) {
    let path = resource_table::insert_path(file.as_ref());
    let mut text = input.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    (path, TextInfo { path, text })
}

fn parse_text<T: AsRef<Path>>(buf: &str, file: &T) -> Result<Parser, ParserError> {
    let mut grammar = VerylGrammar::new();
    parse(buf, file, &mut grammar)?;
    let veryl = grammar.veryl.ok_or(anyhow!("parse failure"))?;
    Ok(Parser { veryl })
}

impl Parser {
    pub fn parse<T: AsRef<Path>>(input: &str, file: &T) -> Result<Self, ParserError> {
        let (_path, text) = prepare_text(input, file);
        // Parse the newline-terminated copy, not the original `input`: the lexer's
        // line-comment regex needs a trailing newline, so a file ending in `// ...`
        // would otherwise fail to lex.
        let buf = text.text.clone();
        text_table::set_current_text(text);
        parse_text(&buf, file)
    }

    /// Parses `input` with best-effort statement/item recovery when strict parsing fails.
    ///
    /// Strict callers (compiler/CLI) should continue using [`Parser::parse`].
    pub fn parse_tolerant<T: AsRef<Path>>(input: &str, file: &T) -> TolerantParseOutput {
        let (_path, orig_text) = prepare_text(input, file);
        let buf = orig_text.text.clone();
        text_table::set_current_text(orig_text);

        let first_err = match parse_text(&buf, file) {
            Ok(parser) => {
                return TolerantParseOutput {
                    parser: Some(parser),
                    errors: Vec::new(),
                };
            }
            Err(err) => err,
        };

        let mut shadow = buf;
        let mut errors = vec![first_err];
        let mut max_reported_offset = errors[0].byte_offset().unwrap_or(0);
        let mut last_attempt: Option<(usize, usize)> = None;

        for _ in 0..MAX_RECOVERY_STEPS {
            let err_pos = errors
                .last()
                .and_then(|e| e.byte_offset())
                .unwrap_or(max_reported_offset)
                .min(shadow.len());

            let Some((start, end)) = compute_recovery_span(&shadow, err_pos) else {
                break;
            };
            if start >= end || Some((start, end)) == last_attempt {
                break;
            }
            last_attempt = Some((start, end));
            mask_range_preserving_offsets(&mut shadow, start, end);

            if !shadow.bytes().any(|b| !b.is_ascii_whitespace()) {
                // Only empty/whitespace remains: return valid empty AST if it parses cleanly.
                let parser = parse_text(&shadow, file).ok();
                return TolerantParseOutput { parser, errors };
            }

            match parse_text(&shadow, file) {
                Ok(parser) => {
                    return TolerantParseOutput {
                        parser: Some(parser),
                        errors,
                    };
                }
                Err(next_err) => {
                    let next_off = next_err.byte_offset().unwrap_or(err_pos);
                    if next_off > max_reported_offset {
                        max_reported_offset = next_off;
                        errors.push(next_err);
                    } else if next_off == err_pos {
                        let Some((w_start, w_end)) = compute_forward_sync_span(&shadow, err_pos)
                        else {
                            break;
                        };
                        if w_start >= w_end || Some((w_start, w_end)) == last_attempt {
                            break;
                        }
                        last_attempt = Some((w_start, w_end));
                        mask_range_preserving_offsets(&mut shadow, w_start, w_end);
                        match parse_text(&shadow, file) {
                            Ok(parser) => {
                                return TolerantParseOutput {
                                    parser: Some(parser),
                                    errors,
                                };
                            }
                            Err(after_widen) => {
                                let after_off = after_widen.byte_offset().unwrap_or(err_pos);
                                if after_off > max_reported_offset {
                                    max_reported_offset = after_off;
                                    errors.push(after_widen);
                                } else {
                                    break;
                                }
                            }
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        TolerantParseOutput {
            parser: None,
            errors,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LexKind {
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Semi,
    SyncKeyword,
    TopKeyword,
    Other,
}

#[derive(Clone, Copy)]
struct LexToken {
    start: usize,
    end: usize,
    kind: LexKind,
    brace_depth: usize,
}

fn is_sync_keyword(word: &str) -> bool {
    matches!(
        word,
        "module"
            | "interface"
            | "package"
            | "pub"
            | "proto"
            | "alias"
            | "embed"
            | "include"
            | "import"
            | "bind"
            | "var"
            | "let"
            | "const"
            | "param"
            | "always_ff"
            | "always_comb"
            | "assign"
            | "inst"
            | "function"
            | "struct"
            | "enum"
            | "union"
            | "type"
            | "modport"
            | "final"
            | "initial"
            | "if"
            | "for"
    )
}

fn is_top_keyword(word: &str) -> bool {
    matches!(
        word,
        "module"
            | "interface"
            | "package"
            | "pub"
            | "proto"
            | "alias"
            | "embed"
            | "include"
            | "import"
            | "bind"
            | "function"
    )
}

fn scan_lex_tokens(src: &str) -> Vec<LexToken> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // String literal
        if b == b'"' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            tokens.push(LexToken {
                start,
                end: i,
                kind: LexKind::Other,
                brace_depth,
            });
            continue;
        }
        // Identifier or keyword
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let word = &src[start..i];
            let kind = if is_top_keyword(word) {
                LexKind::TopKeyword
            } else if is_sync_keyword(word) {
                LexKind::SyncKeyword
            } else {
                LexKind::Other
            };
            tokens.push(LexToken {
                start,
                end: i,
                kind,
                brace_depth,
            });
            continue;
        }
        // UTF-8 multi-byte or punctuation
        let ch_len = src[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        let start = i;
        let end = i + ch_len;
        let kind = match b {
            b'{' => {
                let d = brace_depth;
                brace_depth += 1;
                tokens.push(LexToken {
                    start,
                    end,
                    kind: LexKind::LBrace,
                    brace_depth: d,
                });
                i = end;
                continue;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                LexKind::RBrace
            }
            b'(' => LexKind::LParen,
            b')' => LexKind::RParen,
            b'[' => LexKind::LBracket,
            b']' => LexKind::RBracket,
            b';' => LexKind::Semi,
            _ => LexKind::Other,
        };
        tokens.push(LexToken {
            start,
            end,
            kind,
            brace_depth,
        });
        i = end;
    }

    tokens
}

fn token_index_at(tokens: &[LexToken], offset: usize) -> Option<usize> {
    if tokens.is_empty() {
        return None;
    }
    if let Some(idx) = tokens
        .iter()
        .position(|t| offset >= t.start && offset < t.end)
    {
        return Some(idx);
    }
    tokens
        .iter()
        .position(|t| t.start >= offset)
        .or_else(|| Some(tokens.len() - 1))
}

fn unit_start_before(tokens: &[LexToken], idx: usize, depth: usize) -> usize {
    let mut paren = 0isize;
    let mut i = idx;
    while i > 0 {
        i -= 1;
        let tok = tokens[i];
        match tok.kind {
            LexKind::RParen | LexKind::RBracket => paren += 1,
            LexKind::LParen | LexKind::LBracket => paren = (paren - 1).max(0),
            LexKind::Semi | LexKind::LBrace | LexKind::RBrace
                if paren == 0 && tok.brace_depth <= depth =>
            {
                return tokens[i + 1].start;
            }
            _ => {}
        }
    }
    tokens[0].start
}

fn compute_recovery_span(src: &str, err_pos: usize) -> Option<(usize, usize)> {
    let tokens = scan_lex_tokens(src);
    let idx = token_index_at(&tokens, err_pos)?;
    let tok = tokens[idx];
    let depth = tok.brace_depth;

    // If error fell on a synchronizing keyword, closing brace, or next top-level keyword,
    // first drop only the incomplete construct immediately preceding it at the same depth.
    if matches!(
        tok.kind,
        LexKind::SyncKeyword | LexKind::TopKeyword | LexKind::RBrace
    ) && idx > 0
    {
        let prev = tokens[idx - 1];
        if !matches!(prev.kind, LexKind::Semi | LexKind::LBrace | LexKind::RBrace)
            && prev.brace_depth == depth
        {
            let prev_start = unit_start_before(&tokens, idx - 1, depth);
            if prev_start < tok.start
                && src[prev_start..tok.start]
                    .bytes()
                    .any(|b| !b.is_ascii_whitespace())
            {
                return Some((prev_start, tok.start));
            }
        }
    }

    compute_forward_span_from_token(&tokens, src, idx)
}

fn compute_forward_sync_span(src: &str, err_pos: usize) -> Option<(usize, usize)> {
    let tokens = scan_lex_tokens(src);
    let idx = token_index_at(&tokens, err_pos)?;
    compute_forward_span_from_token(&tokens, src, idx)
}

fn compute_forward_span_from_token(
    tokens: &[LexToken],
    src: &str,
    idx: usize,
) -> Option<(usize, usize)> {
    let tok = tokens[idx];
    let depth = tok.brace_depth;
    let start = unit_start_before(tokens, idx, depth);
    let mut rel_brace = 0isize;
    let mut rel_paren = 0isize;
    let mut j = idx;

    while j < tokens.len() {
        let cur = tokens[j];
        match cur.kind {
            LexKind::LParen | LexKind::LBracket => rel_paren += 1,
            LexKind::RParen | LexKind::RBracket => rel_paren = (rel_paren - 1).max(0),
            LexKind::LBrace => rel_brace += 1,
            LexKind::RBrace => {
                if rel_brace == 0 && rel_paren == 0 {
                    // Top-level orphan `}` belongs to the malformed declaration; inner `}` closes the valid outer block.
                    let end = if depth == 0 { cur.end } else { cur.start };
                    return (start < end)
                        .then_some((start, end))
                        .or(Some((cur.start, cur.end)));
                }
                rel_brace -= 1;
                if rel_brace == 0 && rel_paren == 0 {
                    return Some((start, cur.end));
                }
            }
            LexKind::Semi if rel_brace == 0 && rel_paren == 0 => {
                return Some((start, cur.end));
            }
            LexKind::SyncKeyword | LexKind::TopKeyword
                if j > idx && rel_brace == 0 && rel_paren == 0 && cur.start > start =>
            {
                return Some((start, cur.start));
            }
            _ => {}
        }
        j += 1;
    }

    Some((start, src.len()))
}

fn mask_range_preserving_offsets(buf: &mut String, start: usize, end: usize) {
    let end = end.min(buf.len());
    if start >= end || !buf.is_char_boundary(start) || !buf.is_char_boundary(end) {
        return;
    }
    let slice = &buf[start..end];
    let mut replacement = String::with_capacity(slice.len());
    for ch in slice.chars() {
        if ch == '\n' || ch == '\r' {
            replacement.push(ch);
        } else {
            for _ in 0..ch.len_utf8() {
                replacement.push(' ');
            }
        }
    }
    buf.replace_range(start..end, &replacement);
}
