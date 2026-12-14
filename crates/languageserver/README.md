# Veryl Language Server

This is a language server implementation of Veryl (`veryl-ls`).

## Supported Features

* Incremental text synchronization (`TextDocumentSyncKind::INCREMENTAL`), `Veryl.toml` / `Veryl.lock` manifest watch reloading, and workspace folder updates
* Rich Markdown hover with IR-evaluated widths, values, clock domains, and doc comments
* Semantic completion (qualified `::`, chained `.`, snippet instantiation, resolve item info, and snapshot fallback)
* Semantic tokens (full document and viewport range)
* Go to definition (`LocationLink`), declaration (`proto`), type definition, and implementation (`interface` / `proto`)
* References (honoring `includeDeclaration`), document highlight (read/write), and workspace symbol search with fuzzy matching
* Document outline (`DocumentSymbol`), folding ranges, smart selection ranges, and `include` document links
* Prepare rename & workspace rename (with shorthand instantiation expansion `(a)` -> `(a: new_name)`)
* Quick-fix code actions (`unused_variable`, `wrong_seperator`, `unused_return`, `undefined_identifier`), missing-port instantiation refactor, and signature help
* Inlay hints (inferred types, evaluated constants, clock domains, parameter names), call/instantiation hierarchy, CodeLens, inactive `#[ifdef]` branch hints, and error-tolerant partial parsing
* Document and range formatting
