//! Run files: one Zstd-compressed Parquet file per recorded run.
//!
//! Why Parquet? It is columnar (computing "sum of tokens" only reads the token
//! columns), compresses well, and every data tool (DuckDB, pandas, polars,
//! Spark) can open it. A run file is something you can commit, upload as a CI
//! artifact, or poke at with `duckdb -c "select * from 'run.parquet'"`.
//!
//! The schema here is meant to stay identical to what a future `vernier serve`
//! daemon flushes to disk, so `vernier diff` works on both.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use arrow::array::{
    Array, ArrayRef, FixedSizeBinaryArray, FixedSizeBinaryBuilder, RecordBatch, StringArray,
    StringBuilder, UInt8Array, UInt8Builder, UInt32Array, UInt32Builder, UInt64Array,
    UInt64Builder,
};
use arrow::datatypes::{DataType, Field, Schema};
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;

use crate::span::{NormalizedSpan, SpanKind, StatusCode};

/// Bump when the column layout changes in a way old readers can't handle.
pub const SCHEMA_VERSION: u32 = 1;

/// Facts about a run, stored in the Parquet footer's key-value metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct RunMeta {
    pub schema_version: u32,
    pub git_sha: Option<String>,
    /// RFC 3339 timestamp.
    pub recorded_at: String,
    pub trace_count: usize,
}

/// A run loaded back from disk.
#[derive(Debug, Clone)]
pub struct Run {
    pub meta: RunMeta,
    pub spans: Vec<NormalizedSpan>,
}

pub fn arrow_schema() -> Schema {
    Schema::new(vec![
        Field::new("trace_id", DataType::FixedSizeBinary(16), false),
        Field::new("span_id", DataType::FixedSizeBinary(8), false),
        Field::new("parent_span_id", DataType::FixedSizeBinary(8), true),
        Field::new("name", DataType::Utf8, false),
        Field::new("start_time_ns", DataType::UInt64, false),
        Field::new("duration_ns", DataType::UInt64, false),
        Field::new("ttft_ns", DataType::UInt64, true),
        Field::new("kind", DataType::UInt8, false),
        Field::new("model", DataType::Utf8, true),
        Field::new("tool_name", DataType::Utf8, true),
        Field::new("tool_args_hash", DataType::FixedSizeBinary(8), true),
        Field::new("input_tokens", DataType::UInt32, true),
        Field::new("output_tokens", DataType::UInt32, true),
        Field::new("status_code", DataType::UInt8, false),
    ])
}

/// Write spans to `path`. Spans are sorted by `(trace_id, start_time_ns)` so
/// all spans of a trace sit next to each other on disk, which keeps the file
/// small (similar values compress well) and makes per-trace scans cheap.
pub fn write_run(
    path: &Path,
    spans: &mut [NormalizedSpan],
    git_sha: Option<String>,
) -> Result<RunMeta> {
    spans.sort_by(|a, b| {
        (a.trace_id, a.start_time_ns, a.span_id).cmp(&(b.trace_id, b.start_time_ns, b.span_id))
    });

    let trace_count = count_traces(spans);
    let meta = RunMeta {
        schema_version: SCHEMA_VERSION,
        git_sha,
        recorded_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        trace_count,
    };

    let schema = Arc::new(arrow_schema());
    let batch = to_record_batch(schema.clone(), spans)?;

    let mut kv = vec![
        KeyValue::new(
            "vernier.schema_version".into(),
            meta.schema_version.to_string(),
        ),
        KeyValue::new("vernier.recorded_at".into(), meta.recorded_at.clone()),
        KeyValue::new("vernier.trace_count".into(), meta.trace_count.to_string()),
    ];
    if let Some(sha) = &meta.git_sha {
        kv.push(KeyValue::new("vernier.git_sha".into(), sha.clone()));
    }
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::try_new(3)?))
        .set_key_value_metadata(Some(kv))
        .build();

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = ArrowWriter::try_new(file, schema, Some(props))?;
    writer.write(&batch)?;
    writer.close()?;
    Ok(meta)
}

fn count_traces(sorted: &[NormalizedSpan]) -> usize {
    let mut n = 0;
    let mut last: Option<[u8; 16]> = None;
    for s in sorted {
        if last != Some(s.trace_id) {
            n += 1;
            last = Some(s.trace_id);
        }
    }
    n
}

fn to_record_batch(schema: Arc<Schema>, spans: &[NormalizedSpan]) -> Result<RecordBatch> {
    let n = spans.len();
    let mut trace_id = FixedSizeBinaryBuilder::with_capacity(n, 16);
    let mut span_id = FixedSizeBinaryBuilder::with_capacity(n, 8);
    let mut parent = FixedSizeBinaryBuilder::with_capacity(n, 8);
    let mut name = StringBuilder::new();
    let mut start = UInt64Builder::with_capacity(n);
    let mut dur = UInt64Builder::with_capacity(n);
    let mut ttft = UInt64Builder::with_capacity(n);
    let mut kind = UInt8Builder::with_capacity(n);
    let mut model = StringBuilder::new();
    let mut tool = StringBuilder::new();
    let mut args = FixedSizeBinaryBuilder::with_capacity(n, 8);
    let mut tin = UInt32Builder::with_capacity(n);
    let mut tout = UInt32Builder::with_capacity(n);
    let mut status = UInt8Builder::with_capacity(n);

    for s in spans {
        trace_id.append_value(s.trace_id)?;
        span_id.append_value(s.span_id)?;
        match s.parent_span_id {
            Some(p) => parent.append_value(p)?,
            None => parent.append_null(),
        }
        name.append_value(&s.name);
        start.append_value(s.start_time_ns);
        dur.append_value(s.duration_ns);
        ttft.append_option(s.ttft_ns);
        kind.append_value(s.kind as u8);
        model.append_option(s.model.as_deref());
        tool.append_option(s.tool_name.as_deref());
        match s.tool_args_hash {
            Some(h) => args.append_value(h)?,
            None => args.append_null(),
        }
        tin.append_option(s.input_tokens);
        tout.append_option(s.output_tokens);
        status.append_value(s.status as u8);
    }

    let cols: Vec<ArrayRef> = vec![
        Arc::new(trace_id.finish()),
        Arc::new(span_id.finish()),
        Arc::new(parent.finish()),
        Arc::new(name.finish()),
        Arc::new(start.finish()),
        Arc::new(dur.finish()),
        Arc::new(ttft.finish()),
        Arc::new(kind.finish()),
        Arc::new(model.finish()),
        Arc::new(tool.finish()),
        Arc::new(args.finish()),
        Arc::new(tin.finish()),
        Arc::new(tout.finish()),
        Arc::new(status.finish()),
    ];
    Ok(RecordBatch::try_new(schema, cols)?)
}

/// Read a run file written by [`write_run`].
pub fn read_run(path: &Path) -> Result<Run> {
    let file = File::open(path).with_context(|| format!("opening run file {}", path.display()))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .with_context(|| format!("{} is not a valid Parquet file", path.display()))?;

    let kv = builder
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .cloned()
        .unwrap_or_default();
    let get = |k: &str| kv.iter().find(|e| e.key == k).and_then(|e| e.value.clone());

    let schema_version: u32 = match get("vernier.schema_version") {
        Some(v) => v.parse().context("bad vernier.schema_version")?,
        None => bail!(
            "{} was not written by vernier (no vernier.schema_version)",
            path.display()
        ),
    };
    if schema_version > SCHEMA_VERSION {
        bail!(
            "{} uses run file schema v{schema_version}, but this vernier only reads up to v{SCHEMA_VERSION}; upgrade vernier",
            path.display()
        );
    }

    let mut spans = Vec::new();
    for batch in builder.build()? {
        read_batch(&batch?, &mut spans)?;
    }
    let meta = RunMeta {
        schema_version,
        git_sha: get("vernier.git_sha"),
        recorded_at: get("vernier.recorded_at").unwrap_or_default(),
        trace_count: count_traces(&spans),
    };
    Ok(Run { meta, spans })
}

fn col<'a, T: 'static>(batch: &'a RecordBatch, name: &str) -> Result<&'a T> {
    batch
        .column_by_name(name)
        .with_context(|| format!("run file is missing column {name}"))?
        .as_any()
        .downcast_ref::<T>()
        .with_context(|| format!("column {name} has an unexpected type"))
}

fn read_batch(batch: &RecordBatch, out: &mut Vec<NormalizedSpan>) -> Result<()> {
    let trace_id = col::<FixedSizeBinaryArray>(batch, "trace_id")?;
    let span_id = col::<FixedSizeBinaryArray>(batch, "span_id")?;
    let parent = col::<FixedSizeBinaryArray>(batch, "parent_span_id")?;
    let name = col::<StringArray>(batch, "name")?;
    let start = col::<UInt64Array>(batch, "start_time_ns")?;
    let dur = col::<UInt64Array>(batch, "duration_ns")?;
    let ttft = col::<UInt64Array>(batch, "ttft_ns")?;
    let kind = col::<UInt8Array>(batch, "kind")?;
    let model = col::<StringArray>(batch, "model")?;
    let tool = col::<StringArray>(batch, "tool_name")?;
    let args = col::<FixedSizeBinaryArray>(batch, "tool_args_hash")?;
    let tin = col::<UInt32Array>(batch, "input_tokens")?;
    let tout = col::<UInt32Array>(batch, "output_tokens")?;
    let status = col::<UInt8Array>(batch, "status_code")?;

    let opt_u64 = |a: &UInt64Array, i: usize| a.is_valid(i).then(|| a.value(i));
    let opt_u32 = |a: &UInt32Array, i: usize| a.is_valid(i).then(|| a.value(i));
    let opt_str = |a: &StringArray, i: usize| a.is_valid(i).then(|| a.value(i).to_owned());

    for i in 0..batch.num_rows() {
        out.push(NormalizedSpan {
            trace_id: trace_id.value(i).try_into()?,
            span_id: span_id.value(i).try_into()?,
            parent_span_id: if parent.is_valid(i) {
                Some(parent.value(i).try_into()?)
            } else {
                None
            },
            name: name.value(i).to_owned(),
            start_time_ns: start.value(i),
            duration_ns: dur.value(i),
            ttft_ns: opt_u64(ttft, i),
            kind: SpanKind::from_u8(kind.value(i)),
            model: opt_str(model, i),
            tool_name: opt_str(tool, i),
            tool_args_hash: if args.is_valid(i) {
                Some(args.value(i).try_into()?)
            } else {
                None
            },
            input_tokens: opt_u32(tin, i),
            output_tokens: opt_u32(tout, i),
            status: StatusCode::from_u8(status.value(i)),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::test_util::span;

    #[test]
    fn roundtrip_preserves_spans_and_metadata() {
        let dir = std::env::temp_dir().join(format!("vernier-test-{}", std::process::id()));
        let path = dir.join("run.parquet");

        let mut llm = span(2, 1, SpanKind::Llm, 5);
        llm.model = Some("gpt-x".into());
        llm.input_tokens = Some(100);
        llm.output_tokens = Some(7);
        llm.ttft_ns = Some(123);
        let mut tool = span(1, 2, SpanKind::Tool, 9);
        tool.tool_name = Some("search".into());
        tool.tool_args_hash = Some([9; 8]);
        tool.parent_span_id = Some([1; 8]);
        tool.status = StatusCode::Error;
        let mut spans = vec![llm.clone(), tool.clone()];

        let meta = write_run(&path, &mut spans, Some("abc123".into())).unwrap();
        assert_eq!(meta.trace_count, 2);

        let run = read_run(&path).unwrap();
        assert_eq!(run.meta.git_sha.as_deref(), Some("abc123"));
        assert_eq!(run.meta.trace_count, 2);
        // Sorted by trace id, so the tool span (trace 1) comes first.
        assert_eq!(run.spans, vec![tool, llm]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn empty_run_roundtrips() {
        let path =
            std::env::temp_dir().join(format!("vernier-empty-{}.parquet", std::process::id()));
        write_run(&path, &mut [], None).unwrap();
        let run = read_run(&path).unwrap();
        assert!(run.spans.is_empty());
        assert_eq!(run.meta.git_sha, None);
        std::fs::remove_file(path).ok();
    }
}
