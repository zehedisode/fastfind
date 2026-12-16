use anyhow::Result;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use crate::engine::Engine;
use crate::tools;

type Writer = Arc<Mutex<tokio::io::BufWriter<Box<dyn AsyncWrite + Unpin + Send>>>>;

/// Desteklenen MCP protokol sürümleri (en yeniden eskiye).
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";

/// İstemcinin istediği sürüm destekleniyorsa onu, aksi halde en güncel sürümü döndür.
fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    match requested {
        Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => SUPPORTED_PROTOCOL_VERSIONS
            .iter()
            .copied()
            .find(|s| *s == v)
            .unwrap_or(LATEST_PROTOCOL_VERSION),
        _ => LATEST_PROTOCOL_VERSION,
    }
}

async fn send_raw(writer: &Writer, line: &str) {
    let mut w = writer.lock().await;
    let _ = w.write_all(line.as_bytes()).await;
    let _ = w.write_all(b"\n").await;
    let _ = w.flush().await;
}

async fn send(writer: &Writer, msg: &Value) {
    let mut w = writer.lock().await;
    if let Ok(line) = serde_json::to_string(msg) {
        let _ = w.write_all(line.as_bytes()).await;
        let _ = w.write_all(b"\n").await;
        let _ = w.flush().await;
    }
}

fn response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

async fn handle_request(
    engine: Arc<Engine>,
    writer: Writer,
    id: Value,
    method: String,
    params: Value,
) {
    match method.as_str() {
        "initialize" => {
            let protocol =
                negotiate_protocol_version(params.get("protocolVersion").and_then(|v| v.as_str()))
                    .to_string();
            let instructions = "FastFind (FF) is a semantic code toolkit backed by language servers (LSP). Prefer symbolic tools over reading whole files: call onboarding if the project has no memories, use get_symbols_overview and find_symbol to understand code, find_referencing_symbols before edits, and replace_symbol_body / insert_after_symbol / insert_before_symbol / rename_symbol for symbol-level edits. Use read_memory/write_memory for durable project knowledge. Line numbers are 0-based; name paths use '/' (e.g. Class/method); relative_path is relative to the project root.";
            let result = json!({
                "protocolVersion": protocol,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "fastfind", "version": env!("CARGO_PKG_VERSION")},
                "instructions": instructions
            });
            send(&writer, &response(id, result)).await;
            // Paylaşılan daemon zaten açılışta ısıtıldı; her yeni oturumun
            // initialize'ı boşta kapatılmış dil sunucusunu yeniden uyandırmasın.
            if !engine.is_shared() {
                engine.warm_up().await;
            }
        }
        "ping" => {
            send(&writer, &response(id, json!({}))).await;
        }
        "tools/list" => {
            // Dislanan arac yoksa hazir JSON kullan: tanimlar her cagrida
            // yeniden kurulup serilestirilmiyor (sicak yol ~0.9ms -> dogrudan yazim).
            let st = engine.current().await;
            if st.project.config.excluded_tools.is_empty() {
                let id_json = serde_json::to_string(&id).unwrap_or_else(|_| "null".to_string());
                let line = format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id_json},\"result\":{{\"tools\":{}}}}}",
                    tools::tool_definitions_json()
                );
                send_raw(&writer, &line).await;
            } else {
                let defs = tools::active_tool_definitions(&engine).await;
                send(&writer, &response(id, json!({"tools": defs}))).await;
            }
        }
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = if name == "activate_project" && engine.is_shared() {
                Err(anyhow::anyhow!(
                    "activate_project is disabled while sharing a daemon across sessions; start fastfind for the target project or set FASTFIND_NO_DAEMON=1"
                ))
            } else {
                tools::call_tool(&engine, &name, &args).await
            };
            let result = match result {
                Ok(text) => json!({
                    "content": [{"type": "text", "text": text}],
                    "isError": false
                }),
                Err(e) => json!({
                    "content": [{"type": "text", "text": format!("Error: {e:#}")}],
                    "isError": true
                }),
            };
            send(&writer, &response(id, result)).await;
        }
        "resources/list" => {
            send(&writer, &response(id, json!({"resources": []}))).await;
        }
        "resources/templates/list" => {
            send(&writer, &response(id, json!({"resourceTemplates": []}))).await;
        }
        "prompts/list" => {
            send(&writer, &response(id, json!({"prompts": []}))).await;
        }
        "logging/setLevel" => {
            send(&writer, &response(id, json!({}))).await;
        }
        other => {
            send(
                &writer,
                &error_response(id, -32601, format!("Method not found: {other}")),
            )
            .await;
        }
    }
}

pub async fn run_stdio(engine: Arc<Engine>) -> Result<()> {
    run_io(engine, tokio::io::stdin(), Box::new(tokio::io::stdout())).await
}

/// MCP JSON-RPC satır akışını herhangi bir okuma/yazma kanalı üzerinden sunar.
/// Hem stdio sunucusu hem de kalıcı yerel daemon bağlantıları bunu kullanır.
pub async fn run_io<R>(
    engine: Arc<Engine>,
    reader: R,
    writer: Box<dyn AsyncWrite + Unpin + Send>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
{
    let writer: Writer = Arc::new(Mutex::new(tokio::io::BufWriter::new(writer)));
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    let mut tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let loop_result: Result<()> = loop {
        while tasks.try_join_next().is_some() {}
        line.clear();
        let n = match reader.read_line(&mut line).await {
            Ok(n) => n,
            Err(e) => break Err(e.into()),
        };
        if n == 0 {
            break Ok(());
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                send(
                    &writer,
                    &error_response(Value::Null, -32700, format!("Parse error: {e}")),
                )
                .await;
                continue;
            }
        };
        // Batch support is not required by MCP, but handle arrays defensively.
        let messages: Vec<Value> = match msg {
            Value::Array(a) => a,
            other => vec![other],
        };
        for m in messages {
            let method = m
                .get("method")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let id = m.get("id").cloned();
            let Some(method) = method else {
                // "method" yok: id varsa geçersiz istek, yoksa bildirim/yanıt.
                if let Some(id) = id {
                    send(
                        &writer,
                        &error_response(id, -32600, "Invalid Request: missing method"),
                    )
                    .await;
                }
                continue;
            };
            let Some(id) = id else {
                // Notification (e.g. notifications/initialized) - nothing to do.
                continue;
            };
            let params = m.get("params").cloned().unwrap_or_else(|| json!({}));
            let engine_cloned = engine.clone();
            let writer_cloned = writer.clone();
            tasks.spawn(async move {
                handle_request(engine_cloned, writer_cloned, id, method, params).await;
            });
        }
    };
    // EOF'ta (veya okuma hatasında) tüm istek görevlerinin bitmesini bekle ki
    // yanıtlar yazılsın; görev panikleri sunucuyu sonlandırmasın.
    while let Some(res) = tasks.join_next().await {
        if let Err(e) = res
            && !e.is_cancelled()
        {
            eprintln!("fastfind: request task failed: {e}");
        }
    }
    loop_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_version_negotiation() {
        assert_eq!(negotiate_protocol_version(Some("2025-06-18")), "2025-06-18");
        assert_eq!(negotiate_protocol_version(Some("2025-03-26")), "2025-03-26");
        assert_eq!(negotiate_protocol_version(Some("2024-11-05")), "2024-11-05");
        assert_eq!(
            negotiate_protocol_version(Some("bogus")),
            LATEST_PROTOCOL_VERSION
        );
        assert_eq!(negotiate_protocol_version(None), LATEST_PROTOCOL_VERSION);
    }
}
