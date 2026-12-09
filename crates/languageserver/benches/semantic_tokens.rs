#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use criterion::{Criterion, Throughput, black_box, criterion_group, criterion_main};
use std::path::PathBuf;
use veryl_analyzer::Analyzer;
use veryl_ls::semantic_tokens::{collect_semantic_tokens, collect_semantic_tokens_with_rope};
use veryl_metadata::Metadata;
use veryl_parser::{Parser, resource_table};

fn build_large_testbench(target_lines: usize) -> String {
    let mut source = String::from(
        "package BenchTypes {\r\n\
         \tenum State { Idle, Run, Done, }\r\n\
         \tstruct Packet { state: State, data: logic<32>, }\r\n\
         \tconst WIDTH: u32 = 32;\r\n\
         \tfunction advance_state(s: input State) -> State { return s; }\r\n\
         }\r\n\
         pub module Leaf #(\r\n\
         \tparam WIDTH: u32 = 32,\r\n\
         \tparam LANES: u32 = 4,\r\n\
         ) (\r\n\
         \tclk: input logic,\r\n\
         \ti: input logic<WIDTH>,\r\n\
         \ten: input logic,\r\n\
         \to: output logic<WIDTH>,\r\n\
         ) {\r\n\
         \tassign o = i;\r\n\
         }\r\n\
         module BenchTop #(param WIDTH: u32 = BenchTypes::WIDTH) (\r\n\
         \tclk: input logic,\r\n\
         \tin_d: input logic<WIDTH>,\r\n\
         \tenable: input logic,\r\n\
         \tout_d: output logic<WIDTH>,\r\n\
         ) {\r\n\
         \t/* 🦀 */ var st: BenchTypes::State;\r\n",
    );

    let instances = target_lines.saturating_sub(source.lines().count() + 3) / 3;
    for idx in 0..instances {
        source.push_str(&format!(
            "\tvar sig_{idx}: logic<WIDTH>;\r\n\
             \tinst u_{idx}: Leaf #(WIDTH, LANES: BenchTypes::WIDTH) (clk, i: in_d, en: enable, o: sig_{idx});\r\n\
             \tlet next_{idx}: BenchTypes::State = BenchTypes::advance_state(st);\r\n"
        ));
    }

    source.push_str(
        "\tassign st = BenchTypes::State::Idle;\r\n\
         \tassign out_d = sig_0;\r\n\
         }\r\n",
    );
    source
}

fn criterion_benchmark(c: &mut Criterion) {
    let source = build_large_testbench(3427);
    let path = PathBuf::from("bench_tb.veryl");
    let metadata = Metadata::create_default("bench_test").unwrap();
    let analyzer = Analyzer::new(&metadata);
    let parser = Parser::parse(&source, &path).unwrap();
    let mut errors = analyzer.analyze_pass1("bench_test", &parser.veryl);
    errors.append(&mut Analyzer::analyze_post_pass1());
    assert!(errors.is_empty(), "{errors:?}");

    let path_id = resource_table::get_path_id(path).unwrap();
    let cursor_tokens = collect_semantic_tokens(path_id, None, Some(&parser.veryl));
    let rope_tokens = collect_semantic_tokens_with_rope(path_id, None, Some(&parser.veryl));
    assert_eq!(cursor_tokens, rope_tokens);
    assert!(cursor_tokens.len() > 1000);

    let mut group = c.benchmark_group("collect_semantic_tokens");
    group.throughput(Throughput::Elements(cursor_tokens.len() as u64));
    group.bench_function("rope_baseline", |b| {
        b.iter(|| collect_semantic_tokens_with_rope(black_box(path_id), None, Some(&parser.veryl)))
    });
    group.bench_function("source_cursor", |b| {
        b.iter(|| collect_semantic_tokens(black_box(path_id), None, Some(&parser.veryl)))
    });
    group.finish();
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
