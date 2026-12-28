//! Explicit spans only. Never export log events, raw errors, URLs or user input.
use anyhow::Result;
use opentelemetry::{
    Context, KeyValue, global,
    trace::{FutureExt, Status, TraceContextExt, Tracer},
};
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::{Resource, trace::SdkTracerProvider};
use std::io::Write;
use std::time::Duration;

pub fn init() -> Result<Option<SdkTracerProvider>> {
    let Ok(endpoint) = std::env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") else {
        return Ok(None);
    };
    if endpoint.is_empty() {
        return Ok(None);
    }
    let exporter = SpanExporter::builder()
        .with_http()
        .with_endpoint(endpoint)
        .with_timeout(Duration::from_secs(2))
        .build()?;
    let provider = SdkTracerProvider::builder()
        .with_resource(
            Resource::builder_empty()
                .with_service_name("timetablebot")
                .build(),
        )
        .with_batch_exporter(exporter)
        .build();
    global::set_tracer_provider(provider.clone());
    Ok(Some(provider))
}

pub fn current() -> Context {
    Context::current()
}

pub fn span(name: &'static str) -> Context {
    let cx = current();
    cx.with_span(global::tracer("timetablebot").start_with_context(name, &cx))
}

pub fn child(name: &'static str) -> Context {
    let cx = current();
    if cx.span().span_context().is_valid() {
        span(name)
    } else {
        cx
    }
}

pub fn tag(key: &'static str, value: &str) {
    current()
        .span()
        .set_attribute(KeyValue::new(key, value.to_owned()));
}

pub fn failed() {
    current()
        .span()
        .set_status(Status::error("operation failed"));
}

pub async fn request<T, E>(
    name: &'static str,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    async {
        let result = future.await;
        if result.is_err() {
            failed();
        }
        result
    }
    .with_context(span(name))
    .await
}

pub fn correlate(item: &mut serde_json::Value) {
    let cx = current();
    let span = cx.span();
    let id = span.span_context();
    if id.is_valid() {
        item["trace_id"] = id.trace_id().to_string().into();
        item["span_id"] = id.span_id().to_string().into();
    }
}

// tracing-subscriber can write a single event across multiple write calls.
#[derive(Default)]
pub struct Log(Vec<u8>);
impl Write for Log {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.write(data)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Drop for Log {
    fn drop(&mut self) {
        let mut out = std::io::stderr().lock();
        if current().span().span_context().is_valid()
            && let Ok(mut item) = serde_json::from_slice::<serde_json::Value>(&self.0)
            && item.is_object()
        {
            correlate(&mut item);
            let _ = writeln!(out, "{item}");
        } else {
            let _ = out.write_all(&self.0);
        }
    }
}

pub fn headers() -> std::collections::HashMap<String, String> {
    use opentelemetry::propagation::TextMapPropagator;
    let mut headers = std::collections::HashMap::new();
    opentelemetry_sdk::propagation::TraceContextPropagator::new()
        .inject_context(&current(), &mut headers);
    headers
}

pub fn extract(headers: &std::collections::HashMap<String, String>) -> Context {
    use opentelemetry::propagation::TextMapPropagator;
    opentelemetry_sdk::propagation::TraceContextPropagator::new().extract(headers)
}

/// Only report failures for background loops with no user request to trace.
pub fn poll_error(name: &'static str) {
    let _guard = span(name).attach();
    failed();
    tracing::warn!(
        event = "poll_failed",
        operation = name,
        "Background request failed"
    );
}
