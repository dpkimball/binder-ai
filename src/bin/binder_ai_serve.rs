//! Engineering intelligence HTTP adapter. Bindb planning + LLM explain/ask.

use std::collections::HashSet;
use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use binder_ai::{
    assess_ask_context, build_ask_prompt, build_explain_prompt, filter_guidance_for_repo,
    filter_linked_docs_strict_for_repo, filter_paths_for_repo, is_repo_known, lang_hint,
    matched_alias, parse_scoped_ask, plan, resolve_correction_id, safe_truncate,
    select_bank_answer, AiClient, AiClientBuilder, AiRequest, CodeintelKnowledge, DomainError,
    IntelError, Knowledge, PlanRequest, PlanResponse, PlanningMetrics, PlanningResult,
    ProcessCodeintelCli, ScopedAskBody, TaskKind,
};
use serde::{Deserialize, Serialize};

struct AppState {
    store: PathBuf,
    codeintel_bin: PathBuf,
    knowledge: CodeintelKnowledge<ProcessCodeintelCli>,
    ai_client: AiClient,
    refresh: RefreshGate,
}

struct RefreshGate {
    enabled: bool,
    token: String,
    allowlist: HashSet<String>,
}

#[derive(Debug, Deserialize)]
struct ExplainRequest {
    #[serde(default)]
    workspace: Option<PathBuf>,
    request: String,
    #[serde(default)]
    max_files: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct AskRequest {
    repo: String,
    question: String,
    #[serde(default)]
    workspace: Option<PathBuf>,
    #[serde(default)]
    max_files: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct StoreQuestionRequest {
    repo: String,
    id: String,
    question: String,
    answer: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    expected_version: Option<u64>,
}

/// Agent correction after `/ask` — upserts by bank id or stable `COR-*` id.
#[derive(Debug, Deserialize)]
struct CorrectQuestionRequest {
    repo: String,
    question: String,
    answer: String,
    /// From `/ask` response `guidance[].id` when correcting a bank row; omit for LLM-only mistakes.
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    /// Required when updating an existing bank row (see `guidance[].version` from `/ask`).
    #[serde(default)]
    expected_version: Option<u64>,
}

/// Answer-only update when the agent already knows the bank id.
#[derive(Debug, Deserialize)]
struct PatchQuestionRequest {
    repo: String,
    id: String,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    expected_version: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct LifecycleQuestionRequest {
    repo: String,
    id: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    expected_version: Option<u64>,
}

#[derive(Debug, Serialize)]
struct ExplainResponse {
    explanation: String,
    files_read: Vec<String>,
    inspection_set_size: usize,
}

#[derive(Debug, Serialize)]
struct AskResponse {
    answer: String,
    answer_source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary_guidance_id: Option<String>,
    repo: String,
    files_read: Vec<String>,
    guidance: Vec<GuidanceOut>,
    linked_docs: Vec<DocRefOut>,
    linked_issues: Vec<IssueRefOut>,
    inspection_set_size: usize,
    planning_result: String,
    /// How to persist a corrected answer after discovering `/ask` was wrong.
    correction: CorrectionHint,
}

#[derive(Debug, Serialize)]
struct CorrectionHint {
    patch_answer: String,
    correct: String,
    note: String,
}

#[derive(Debug, Serialize)]
struct GuidanceOut {
    id: String,
    question: String,
    answer: String,
    version: u64,
    match_score: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_alias: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StaleVersionBody {
    error: String,
    repo: String,
    id: String,
    current_version: u64,
}

#[derive(Debug, Serialize)]
struct DocRefOut {
    repo: String,
    path: String,
    kind: String,
    title: String,
}

#[derive(Debug, Serialize)]
struct IssueRefOut {
    number: u64,
    title: String,
}

#[derive(Debug, Serialize)]
struct StoreQuestionResponse {
    stored: bool,
    repo: String,
    id: String,
}

#[derive(Debug, Serialize)]
struct CorrectQuestionResponse {
    updated: bool,
    repo: String,
    id: String,
}

#[derive(Debug, Serialize)]
struct PatchQuestionResponse {
    updated: bool,
    repo: String,
    id: String,
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("{err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args
        .iter()
        .any(|a| a == "-V" || a == "--version" || a == "version")
    {
        println!("binder-ai-serve {}", env!("CARGO_PKG_VERSION"));
        println!("commit: {}", env!("BINDER_AI_GIT_SHA"));
        println!("built: {}", env!("BINDER_AI_BUILD_DATE"));
        return Ok(());
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        eprintln!("binder-ai-serve --store DIR [--listen HOST:PORT] [--codeintel BIN]");
        eprintln!("  -V, --version    Print version and build provenance");
        eprintln!("  default listen: 127.0.0.1:7841 (override with --listen or BINDER_AI_LISTEN)");
        eprintln!(
            "  no authentication on plan/ask/explain; do not publish the port without an access control in front of it"
        );
        eprintln!("  POST /refresh requires Authorization: Bearer and REFRESH_TRIGGER_ENABLED");
        eprintln!("  BINDER_AI_WORKSPACE: default PlanRequest.workspace when JSON omits it");
        eprintln!("  POST /plan  POST /federation/impact  POST /explain  POST /ask  POST /questions  POST /questions/correct  PATCH /questions");
        eprintln!("  POST /questions/retire  POST /questions/reactivate  POST /questions/delete");
        eprintln!("  POST /knowledge/engineering/* — aliases for engineering routes above");
        return Ok(());
    }
    let store = flag(&args, "--store")
        .or_else(|| env::var("BINDER_AI_CODEINTEL_STORE").ok())
        .ok_or("missing --store (or BINDER_AI_CODEINTEL_STORE)")?;
    let listen = flag(&args, "--listen")
        .or_else(|| env::var("BINDER_AI_LISTEN").ok())
        .unwrap_or_else(|| "127.0.0.1:7841".into());
    let codeintel = flag(&args, "--codeintel")
        .unwrap_or_else(|| env::var("CODEINTEL_BIN").unwrap_or_else(|_| "codeintel".into()));
    let addr: SocketAddr = listen
        .parse()
        .map_err(|err| format!("listen {listen}: {err}"))?;
    if !addr.ip().is_loopback() {
        eprintln!(
            "warning: listening on {addr} with no authentication; do not publish this port without an access control in front of it"
        );
    }

    match binder_ai::install_bank_prefixes_from_env() {
        Ok(Some(path)) => eprintln!("bank prefixes loaded from {}", path.display()),
        Ok(None) => eprintln!(
            "bank prefixes: empty (set BINDER_WORKSPACE_PROFILE or $BINDER_AI_WORKSPACE/binder-profile.toml)"
        ),
        Err(err) => return Err(err),
    }

    let store_path = PathBuf::from(&store);
    let codeintel_bin = PathBuf::from(&codeintel);
    let knowledge = CodeintelKnowledge::new(
        store_path.clone(),
        Vec::new(),
        ProcessCodeintelCli {
            bin: codeintel_bin.clone(),
        },
    );
    let ai_client = AiClientBuilder::new().build();
    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/plan", post(plan_handler))
        .route("/federation/impact", post(federation_impact_handler))
        .route("/refresh", post(refresh_handler))
        .route("/explain", post(explain_handler))
        .route("/ask", post(ask_handler))
        .route("/questions", post(questions_handler))
        .route("/questions/correct", post(correct_question_handler))
        .route("/questions", patch(patch_question_handler))
        .route("/questions/retire", post(retire_question_handler))
        .route("/questions/reactivate", post(reactivate_question_handler))
        .route("/questions/delete", post(delete_question_handler))
        .route("/knowledge/engineering/plan", post(plan_handler))
        .route("/knowledge/engineering/explain", post(explain_handler))
        .route("/knowledge/engineering/ask", post(ask_handler))
        .route("/knowledge/engineering/questions", post(questions_handler))
        .route(
            "/knowledge/engineering/questions/correct",
            post(correct_question_handler),
        )
        .route(
            "/knowledge/engineering/questions",
            patch(patch_question_handler),
        )
        .route(
            "/knowledge/engineering/questions/retire",
            post(retire_question_handler),
        )
        .route(
            "/knowledge/engineering/questions/reactivate",
            post(reactivate_question_handler),
        )
        .route(
            "/knowledge/engineering/questions/delete",
            post(delete_question_handler),
        )
        .route("/knowledge/:domain/ask", post(knowledge_scoped_ask_handler))
        .with_state(Arc::new(AppState {
            store: store_path,
            codeintel_bin,
            knowledge,
            ai_client,
            refresh: refresh_gate_from_env(),
        }));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|err| err.to_string())?;
    eprintln!("binder-ai-serve listening on {addr}");
    axum::serve(listener, app)
        .await
        .map_err(|err| err.to_string())
}

async fn health_handler(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let mut body = serde_json::json!({
        "ok": true,
        "service": "binder-ai-serve",
    });
    let manifest_path = state.store.join("question-bank-index.json");
    match std::fs::read_to_string(&manifest_path) {
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(manifest) => {
                let rows_parsed = manifest
                    .get("rows_parsed")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let rows_active = manifest
                    .get("rows_active")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let conflicts = manifest
                    .get("conflicts")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                body["question_bank_indexed_sha"] = manifest
                    .get("binder_workspace_sha")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                body["question_bank_rows_parsed"] = rows_parsed.into();
                body["question_bank_rows_active"] = rows_active.into();
                body["question_bank_stale"] =
                    serde_json::Value::Bool(conflicts > 0 || rows_active < rows_parsed);
            }
            Err(_) => {
                body["question_bank_stale"] = true.into();
            }
        },
        Err(_) => {
            body["question_bank_stale"] = true.into();
        }
    }
    Json(body)
}

fn refresh_gate_from_env() -> RefreshGate {
    let enabled = matches!(
        env::var("REFRESH_TRIGGER_ENABLED").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    );
    let token = env::var("REFRESH_TRIGGER_TOKEN")
        .unwrap_or_default()
        .trim()
        .to_string();
    let allowlist = env::var("REFRESH_REPO_ALLOWLIST")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    RefreshGate {
        enabled,
        token,
        allowlist,
    }
}

fn tokens_equal(presented: &str, expected: &str) -> bool {
    let a = presented.as_bytes();
    let b = expected.as_bytes();
    let mut diff = a.len() ^ b.len();
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

fn authorize_refresh(gate: &RefreshGate, presented: Option<&str>) -> Result<(), StatusCode> {
    if !gate.enabled || gate.token.is_empty() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    match presented {
        Some(token) if tokens_equal(token.trim(), gate.token.trim()) => Ok(()),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

fn refresh_repo_name(repo: &str, allowlist: &HashSet<String>) -> Result<String, String> {
    let name = repo.trim();
    let ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-');
    if !ok {
        return Err("repo must match ^[A-Za-z0-9._-]+$".into());
    }
    if !allowlist.contains(name) {
        return Err("repo is not on the refresh allowlist".into());
    }
    Ok(name.to_string())
}

fn utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let hh = tod / 3600;
    let mm = (tod % 3600) / 60;
    let ss = tod % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

fn write_refresh_queue(store: &Path, name: &str) -> Result<(), String> {
    let dir = store.join("refresh-queue");
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let path = dir.join(name);
    std::fs::write(&path, utc_timestamp()).map_err(|err| err.to_string())
}

fn apply_refresh(
    store: &Path,
    gate: &RefreshGate,
    presented: Option<&str>,
    repo: &str,
) -> Result<String, (StatusCode, String)> {
    authorize_refresh(gate, presented).map_err(|code| {
        let msg = if code == StatusCode::SERVICE_UNAVAILABLE {
            "refresh trigger is not configured"
        } else {
            "unauthorized"
        };
        (code, msg.into())
    })?;
    let name =
        refresh_repo_name(repo, &gate.allowlist).map_err(|err| (StatusCode::BAD_REQUEST, err))?;
    write_refresh_queue(store, &name).map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err))?;
    Ok(name)
}

fn bearer_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let token = value.strip_prefix("Bearer ")?;
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshRequest {
    repo: String,
}

async fn refresh_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    body: Result<Json<RefreshRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    let presented = bearer_token(&headers);
    let repo = match body {
        Ok(Json(request)) => request.repo,
        Err(_) => {
            authorize_refresh(&state.refresh, presented).map_err(|code| {
                let msg = if code == StatusCode::SERVICE_UNAVAILABLE {
                    "refresh trigger is not configured"
                } else {
                    "unauthorized"
                };
                (code, msg.to_string())
            })?;
            return Err((
                StatusCode::BAD_REQUEST,
                "body must be {\"repo\":\"<name>\"}".into(),
            ));
        }
    };
    let name = apply_refresh(&state.store, &state.refresh, presented, &repo)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "queued": name })),
    ))
}

const FEDERATION_MAX_PATHS: usize = 200;

#[derive(Debug, Deserialize)]
struct FederationImpactRequest {
    repo: String,
    paths: Vec<String>,
}

fn validate_federation_request(req: &FederationImpactRequest) -> Result<(), String> {
    let repo = req.repo.trim();
    if repo.is_empty()
        || !repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        return Err("repo must be a codeintel repository name".into());
    }
    if req.paths.is_empty() {
        return Err("paths must not be empty".into());
    }
    if req.paths.len() > FEDERATION_MAX_PATHS {
        return Err(format!("at most {FEDERATION_MAX_PATHS} paths"));
    }
    for path in &req.paths {
        if path.len() > 1024 || path.contains('\0') || path.contains('\n') {
            return Err("invalid path".into());
        }
    }
    Ok(())
}

async fn federation_impact_handler(
    State(state): State<Arc<AppState>>,
    Json(request): Json<FederationImpactRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    validate_federation_request(&request).map_err(|err| (StatusCode::BAD_REQUEST, err))?;
    let repo = request.repo.trim().to_string();
    let mut cmd = Command::new(&state.codeintel_bin);
    cmd.arg("federation")
        .arg("--store")
        .arg(&state.store)
        .arg("--repo")
        .arg(&repo);
    for path in &request.paths {
        cmd.arg("--path").arg(path);
    }
    let output = cmd.output().map_err(|err| {
        (
            StatusCode::BAD_GATEWAY,
            format!("codeintel federation: {err}"),
        )
    })?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let err = err.trim();
        let err = if err.len() > 500 { &err[..500] } else { err };
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("codeintel federation failed: {err}"),
        ));
    }
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|err| {
        (
            StatusCode::BAD_GATEWAY,
            format!("codeintel federation json: {err}"),
        )
    })?;
    Ok(Json(body))
}

async fn plan_handler(
    State(state): State<Arc<AppState>>,
    Json(mut request): Json<PlanRequest>,
) -> Result<Json<binder_ai::AgentPlan>, (StatusCode, String)> {
    apply_default_workspace(&mut request.workspace);
    match plan(&state.knowledge, &request) {
        Ok(response) => Ok(Json(response.for_agent())),
        Err(IntelError::EmptyRequest) => Err((StatusCode::BAD_REQUEST, "empty request".into())),
        Err(err) => Err((StatusCode::BAD_GATEWAY, err.to_string())),
    }
}

async fn explain_handler(
    State(state): State<Arc<AppState>>,
    Json(mut request): Json<ExplainRequest>,
) -> Result<Json<ExplainResponse>, (StatusCode, String)> {
    apply_default_workspace(&mut request.workspace);
    let text = request.request.trim().to_string();
    if text.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "empty request".into()));
    }

    let plan_request = PlanRequest {
        workspace: request.workspace.clone(),
        request: text.clone(),
        since_sha: None,
        binds: Vec::new(),
    };
    let plan_response = plan_or_bad_gateway(&state.knowledge, &plan_request)?;

    let workspace = request
        .workspace
        .as_deref()
        .unwrap_or_else(|| Path::new("."));
    let max_files = request.max_files.unwrap_or(8).min(20);
    let (file_sections, files_read) = read_plan_files(
        workspace,
        &plan_response.resolved_execution_paths,
        max_files,
        None,
    )
    .await;

    if files_read.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "no files readable from workspace; provide workspace path".into(),
        ));
    }

    let prompt = build_explain_prompt(&text, &plan_response, &file_sections);
    let explanation = run_llm(&state.ai_client, prompt).await?;

    Ok(Json(ExplainResponse {
        explanation,
        files_read,
        inspection_set_size: plan_response.inspection_set.len(),
    }))
}

async fn ask_handler(
    State(state): State<Arc<AppState>>,
    Json(mut request): Json<AskRequest>,
) -> Result<Json<AskResponse>, (StatusCode, String)> {
    apply_default_workspace(&mut request.workspace);
    execute_ask(
        &state,
        AskRequest {
            repo: request.repo,
            question: request.question,
            workspace: request.workspace,
            max_files: request.max_files,
        },
    )
    .await
}

async fn knowledge_scoped_ask_handler(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(domain): axum::extract::Path<String>,
    Json(mut body): Json<ScopedAskBody>,
) -> Result<Json<AskResponse>, (StatusCode, String)> {
    apply_default_workspace(&mut body.workspace);
    let (_domain, repo, workspace, max_files) =
        parse_scoped_ask(&domain, &body).map_err(domain_error_status)?;
    execute_ask(
        &state,
        AskRequest {
            repo,
            question: body.question,
            workspace,
            max_files,
        },
    )
    .await
}

fn domain_error_status(err: DomainError) -> (StatusCode, String) {
    let status = match &err {
        DomainError::UnknownDomain(_) => StatusCode::NOT_FOUND,
        DomainError::DomainNotLive { .. } => StatusCode::NOT_IMPLEMENTED,
        DomainError::InvalidScope { .. } | DomainError::EmptyRepo | DomainError::EmptyQuestion => {
            StatusCode::BAD_REQUEST
        }
    };
    (status, err.to_string())
}

async fn execute_ask(
    state: &AppState,
    request: AskRequest,
) -> Result<Json<AskResponse>, (StatusCode, String)> {
    let repo = request.repo.trim().to_string();
    let question = request.question.trim().to_string();
    if repo.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "empty repo".into()));
    }
    if question.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "empty question".into()));
    }

    let indexed_repos = state
        .knowledge
        .indexed_repos()
        .map_err(|err| (StatusCode::BAD_GATEWAY, err.message))?;
    if !is_repo_known(&repo, &indexed_repos) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("repo not indexed: {repo}"),
        ));
    }

    if let Ok(fast_guidance) = state.knowledge.guidance(&question, Some(&repo)) {
        let repo_guidance_fast = filter_guidance_for_repo(&fast_guidance, &repo);
        if let Some((id, answer, _score)) =
            select_bank_answer(&repo, &question, &repo_guidance_fast)
        {
            let winning = repo_guidance_fast
                .iter()
                .find(|g| g.id == id)
                .expect("select_bank_answer id must exist in filtered guidance");
            return Ok(Json(ask_response_from_parts(
                answer,
                "bank",
                Some(id),
                repo,
                vec![],
                vec![guidance_out(winning, &question)],
                vec![],
                vec![],
                0,
                &guidance_only_plan_stub(),
            )));
        }
    }

    let plan_request = PlanRequest {
        workspace: request.workspace.clone(),
        request: format!("{repo}: {question}"),
        since_sha: None,
        binds: Vec::new(),
    };
    let plan_response = plan_or_bad_gateway(&state.knowledge, &plan_request)?;

    let repo_guidance = filter_guidance_for_repo(&plan_response.guidance, &repo);

    if let Some((id, answer, _score)) = select_bank_answer(&repo, &question, &repo_guidance) {
        let winning = repo_guidance
            .iter()
            .find(|g| g.id == id)
            .expect("select_bank_answer id must exist in filtered guidance");
        return Ok(Json(ask_response_from_parts(
            answer,
            "bank",
            Some(id),
            repo,
            vec![],
            vec![guidance_out(winning, &question)],
            vec![],
            vec![],
            plan_response.inspection_set.len(),
            &plan_response,
        )));
    }

    let repo_docs = filter_linked_docs_strict_for_repo(&plan_response.linked_docs, &repo);

    let workspace = request
        .workspace
        .as_deref()
        .unwrap_or_else(|| Path::new("."));
    let max_files = request.max_files.unwrap_or(8).min(20);
    let scoped_paths = filter_paths_for_repo(&plan_response.resolved_execution_paths, &repo);
    let (mut file_sections, files_read) =
        read_plan_files(workspace, &scoped_paths, max_files, None).await;

    let doc_sections = read_linked_doc_sections(workspace, &repo_docs, 3).await;
    let repo_doc_sections = doc_sections.len();
    file_sections.extend(doc_sections);

    if let Err(reason) = assess_ask_context(
        &repo,
        &plan_response,
        &files_read,
        repo_doc_sections,
        &repo_guidance,
    ) {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, reason.message()));
    }

    let prompt = build_ask_prompt(
        &repo,
        &question,
        &plan_response,
        &file_sections,
        &repo_guidance,
        true,
    );
    let answer = run_llm(&state.ai_client, prompt).await?;

    Ok(Json(ask_response_from_parts(
        answer,
        "inference",
        None,
        repo,
        files_read,
        repo_guidance
            .iter()
            .map(|g| guidance_out(g, &question))
            .collect(),
        repo_docs
            .iter()
            .take(5)
            .map(|d| DocRefOut {
                repo: d.repo.clone(),
                path: d.path.clone(),
                kind: d.kind.clone(),
                title: d.title.clone(),
            })
            .collect(),
        plan_response
            .linked_issues
            .iter()
            .take(5)
            .map(|i| IssueRefOut {
                number: i.number,
                title: i.title.clone(),
            })
            .collect(),
        plan_response.inspection_set.len(),
        &plan_response,
    )))
}

fn guidance_out(g: &binder_ai::GuidanceSummary, user_question: &str) -> GuidanceOut {
    GuidanceOut {
        id: g.id.clone(),
        question: g.question.clone(),
        answer: g.answer.clone(),
        version: g.version,
        match_score: g.match_score,
        matched_alias: matched_alias(user_question, g),
    }
}

#[allow(clippy::too_many_arguments)]
fn guidance_only_plan_stub() -> PlanResponse {
    PlanResponse {
        planning_source: "bindb",
        planning_result: PlanningResult::Resolved,
        fallback_required: false,
        fallback_reason: None,
        repository_discovery_recommended: false,
        primary_source: "bindb",
        inspection_set: vec![],
        resolved_execution_paths: vec![],
        unresolved: vec![],
        reasoning: String::new(),
        doctrine: vec![],
        impact: vec![],
        recent_changes: vec![],
        linked_issues: vec![],
        linked_prs: vec![],
        linked_docs: vec![],
        linked_skills: vec![],
        origin_issues: vec![],
        matched_kind: String::new(),
        file_roles: vec![],
        touch_sequence: vec![],
        matched_summary: String::new(),
        task_hint: String::new(),
        metrics: PlanningMetrics {
            planning_source: "bindb",
            planning_result: PlanningResult::Resolved,
            fallback_required: false,
            fallback_reason: None,
            inspection_set_size: 0,
            files_opened_from_inspection_set: 0,
            repository_search_performed: false,
        },
        guidance: vec![],
    }
}

#[allow(clippy::too_many_arguments)]
fn ask_response_from_parts(
    answer: String,
    answer_source: &str,
    primary_guidance_id: Option<String>,
    repo: String,
    files_read: Vec<String>,
    guidance: Vec<GuidanceOut>,
    linked_docs: Vec<DocRefOut>,
    linked_issues: Vec<IssueRefOut>,
    inspection_set_size: usize,
    plan_response: &PlanResponse,
) -> AskResponse {
    AskResponse {
        answer,
        answer_source: answer_source.into(),
        primary_guidance_id,
        repo,
        files_read,
        guidance,
        linked_docs,
        linked_issues,
        inspection_set_size,
        planning_result: format!("{:?}", plan_response.planning_result)
            .to_lowercase()
            .replace(' ', "_"),
        correction: CorrectionHint {
            patch_answer: "PATCH /questions { repo, id, answer }".into(),
            correct: "POST /questions/correct { repo, question, answer, id? }".into(),
            note: "Use guidance[].id from this response when correcting a wrong bank answer; \
                   omit id when the LLM answer was wrong and no bank row matched."
                .into(),
        },
    }
}

async fn correct_question_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CorrectQuestionRequest>,
) -> Result<Json<CorrectQuestionResponse>, (StatusCode, String)> {
    let repo = body.repo.trim().to_string();
    let question = body.question.trim().to_string();
    let answer = body.answer.trim().to_string();
    if repo.is_empty() || question.is_empty() || answer.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "repo, question, and answer are required".into(),
        ));
    }
    let id = resolve_correction_id(body.id.as_deref(), &question);
    run_codeintel_put(
        &state,
        &repo,
        &id,
        &question,
        &answer,
        body.reason.as_deref(),
        body.expected_version,
    )
    .await?;
    Ok(Json(CorrectQuestionResponse {
        updated: true,
        repo,
        id,
    }))
}

async fn patch_question_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<PatchQuestionRequest>,
) -> Result<Json<PatchQuestionResponse>, (StatusCode, String)> {
    let repo = body.repo.trim().to_string();
    let id = body.id.trim().to_string();
    let answer = body
        .answer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let aliases: Vec<String> = body
        .aliases
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if repo.is_empty() || id.is_empty() || (answer.is_none() && aliases.is_empty()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "repo, id, and at least one of answer or aliases are required".into(),
        ));
    }
    run_codeintel_patch(
        &state,
        &repo,
        &id,
        answer,
        if aliases.is_empty() {
            None
        } else {
            Some(aliases.as_slice())
        },
        body.reason.as_deref(),
        body.expected_version,
    )
    .await?;
    Ok(Json(PatchQuestionResponse {
        updated: true,
        repo,
        id,
    }))
}

fn cross_repo_question_id(id: &str) -> bool {
    id.starts_with('X')
}

fn validate_question_repo_id(repo: &str, id: &str) -> Result<(), (StatusCode, String)> {
    if id.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "id is required".into()));
    }
    if repo.is_empty() && !cross_repo_question_id(id) {
        return Err((
            StatusCode::BAD_REQUEST,
            "repo is required (omit only for cross-repo X* ids)".into(),
        ));
    }
    Ok(())
}

async fn questions_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<StoreQuestionRequest>,
) -> Result<Json<StoreQuestionResponse>, (StatusCode, String)> {
    let repo = body.repo.trim().to_string();
    let id = body.id.trim().to_string();
    let question = body.question.trim().to_string();
    let answer = body.answer.trim().to_string();
    validate_question_repo_id(&repo, &id)?;
    if question.is_empty() || answer.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "question and answer are required".into(),
        ));
    }
    run_codeintel_put(
        &state,
        &repo,
        &id,
        &question,
        &answer,
        body.reason.as_deref(),
        body.expected_version,
    )
    .await?;
    Ok(Json(StoreQuestionResponse {
        stored: true,
        repo,
        id,
    }))
}

async fn retire_question_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<LifecycleQuestionRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    lifecycle_handler(&state, "retire-question", body).await
}

async fn reactivate_question_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<LifecycleQuestionRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    lifecycle_handler(&state, "reactivate-question", body).await
}

async fn delete_question_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<LifecycleQuestionRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    lifecycle_handler(&state, "delete-question", body).await
}

async fn lifecycle_handler(
    state: &AppState,
    subcommand: &str,
    body: LifecycleQuestionRequest,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = body.repo.trim().to_string();
    let id = body.id.trim().to_string();
    if repo.is_empty() || id.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "repo and id are required".into()));
    }
    let stdout = run_codeintel_lifecycle(
        state,
        subcommand,
        &repo,
        &id,
        body.reason.as_deref(),
        body.expected_version,
    )
    .await?;
    let value: serde_json::Value =
        serde_json::from_str(&stdout).map_err(|err| (StatusCode::BAD_GATEWAY, err.to_string()))?;
    Ok(Json(value))
}

async fn run_codeintel_put(
    state: &AppState,
    repo: &str,
    id: &str,
    question: &str,
    answer: &str,
    reason: Option<&str>,
    expected_version: Option<u64>,
) -> Result<(), (StatusCode, String)> {
    let mut cmd = Command::new(&state.codeintel_bin);
    cmd.args([
        "put-question",
        "--store",
        &state.store.display().to_string(),
        "--repo",
        &normalize_repo_arg(repo),
        "--id",
        id,
        "--question",
        question,
        "--answer",
        answer,
    ]);
    append_write_opts(&mut cmd, reason, expected_version);
    map_codeintel_output(cmd.output(), "put-question")
}

async fn run_codeintel_patch(
    state: &AppState,
    repo: &str,
    id: &str,
    answer: Option<&str>,
    aliases: Option<&[String]>,
    reason: Option<&str>,
    expected_version: Option<u64>,
) -> Result<(), (StatusCode, String)> {
    let mut cmd = Command::new(&state.codeintel_bin);
    cmd.args([
        "patch-question",
        "--store",
        &state.store.display().to_string(),
        "--repo",
        &normalize_repo_arg(repo),
        "--id",
        id,
    ]);
    if let Some(answer) = answer {
        cmd.args(["--answer", answer]);
    }
    if let Some(aliases) = aliases {
        for alias in aliases {
            cmd.args(["--aliases", alias]);
        }
    }
    append_write_opts(&mut cmd, reason, expected_version);
    map_codeintel_output(cmd.output(), "patch-question")
}

async fn run_codeintel_lifecycle(
    state: &AppState,
    subcommand: &str,
    repo: &str,
    id: &str,
    reason: Option<&str>,
    expected_version: Option<u64>,
) -> Result<String, (StatusCode, String)> {
    let mut cmd = Command::new(&state.codeintel_bin);
    cmd.args([
        subcommand,
        "--store",
        &state.store.display().to_string(),
        "--repo",
        &normalize_repo_arg(repo),
        "--id",
        id,
    ]);
    append_write_opts(&mut cmd, reason, expected_version);
    let output = cmd.output().map_err(|err| {
        (
            StatusCode::BAD_GATEWAY,
            format!("codeintel spawn failed: {err}"),
        )
    })?;
    if output.status.code() == Some(2) {
        return Err(stale_version_error(&output));
    }
    if !output.status.success() {
        return Err(codeintel_failure(subcommand, &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn append_write_opts(cmd: &mut Command, reason: Option<&str>, expected_version: Option<u64>) {
    if let Some(reason) = reason.filter(|s| !s.is_empty()) {
        cmd.args(["--reason", reason]);
    }
    if let Some(version) = expected_version {
        cmd.args(["--expected-version", &version.to_string()]);
    }
}

fn map_codeintel_output(
    result: std::io::Result<std::process::Output>,
    subcommand: &str,
) -> Result<(), (StatusCode, String)> {
    let output = result.map_err(|err| {
        (
            StatusCode::BAD_GATEWAY,
            format!("codeintel spawn failed: {err}"),
        )
    })?;
    if output.status.code() == Some(2) {
        return Err(stale_version_error(&output));
    }
    if !output.status.success() {
        return Err(codeintel_failure(subcommand, &output));
    }
    Ok(())
}

fn stale_version_error(output: &std::process::Output) -> (StatusCode, String) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    if let Ok(body) = serde_json::from_str::<StaleVersionBody>(stderr.trim()) {
        return (
            StatusCode::CONFLICT,
            serde_json::to_string(&body).unwrap_or_else(|_| stderr.to_string()),
        );
    }
    (StatusCode::CONFLICT, stderr.trim().to_string())
}

fn codeintel_failure(subcommand: &str, output: &std::process::Output) -> (StatusCode, String) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let msg = format!("codeintel {subcommand} failed: {stderr}");
    if stderr.contains("not found") {
        return (StatusCode::NOT_FOUND, msg);
    }
    (StatusCode::BAD_GATEWAY, msg)
}

fn normalize_repo_arg(repo: &str) -> String {
    if repo == "cross" {
        "cross".to_string()
    } else {
        repo.to_string()
    }
}

fn apply_default_workspace(workspace: &mut Option<PathBuf>) {
    if workspace.is_none() {
        if let Ok(root) = env::var("BINDER_AI_WORKSPACE") {
            if !root.is_empty() {
                *workspace = Some(PathBuf::from(root));
            }
        }
    }
}

fn plan_or_bad_gateway(
    knowledge: &CodeintelKnowledge<ProcessCodeintelCli>,
    request: &PlanRequest,
) -> Result<PlanResponse, (StatusCode, String)> {
    match plan(knowledge, request) {
        Ok(r) => Ok(r),
        Err(IntelError::EmptyRequest) => Err((StatusCode::BAD_REQUEST, "empty request".into())),
        Err(err) => Err((StatusCode::BAD_GATEWAY, err.to_string())),
    }
}

async fn read_plan_files(
    workspace: &Path,
    paths: &[String],
    max_files: usize,
    repo_filter: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let paths: Vec<String> = if let Some(repo) = repo_filter {
        filter_paths_for_repo(paths, repo)
    } else {
        paths.to_vec()
    };

    let canonical_workspace = tokio::fs::canonicalize(workspace).await.ok();
    let mut file_sections = Vec::new();
    let mut files_read = Vec::new();
    for rel_path in paths.iter().take(max_files) {
        let full_path = workspace.join(rel_path);
        if let Some(ref cws) = canonical_workspace {
            match tokio::fs::canonicalize(&full_path).await {
                Ok(canonical_full) if canonical_full.starts_with(cws) => {}
                _ => continue,
            }
        }
        if let Ok(contents) = tokio::fs::read_to_string(&full_path).await {
            let lang = lang_hint(rel_path);
            let excerpt = safe_truncate(&contents, 4000);
            file_sections.push(format!("### {rel_path}\n```{lang}\n{excerpt}\n```"));
            files_read.push(rel_path.clone());
        }
    }
    (file_sections, files_read)
}

async fn read_linked_doc_sections(
    workspace: &Path,
    docs: &[binder_ai::LinkedDocSummary],
    max_docs: usize,
) -> Vec<String> {
    let canonical_workspace = tokio::fs::canonicalize(workspace).await.ok();
    let mut sections = Vec::new();
    for doc in docs.iter().take(max_docs) {
        let rel_path = format!("{}/{}", doc.repo, doc.path);
        let full_path = workspace.join(&rel_path);
        if let Some(ref cws) = canonical_workspace {
            match tokio::fs::canonicalize(&full_path).await {
                Ok(canonical_full) if canonical_full.starts_with(cws) => {}
                _ => continue,
            }
        }
        if let Ok(contents) = tokio::fs::read_to_string(&full_path).await {
            let excerpt = safe_truncate(&contents, 3000);
            sections.push(format!(
                "### {rel_path} ({}/{})\n```markdown\n{excerpt}\n```",
                doc.repo, doc.kind
            ));
        }
    }
    sections
}

async fn run_llm(ai_client: &AiClient, prompt: String) -> Result<String, (StatusCode, String)> {
    let ai_request = AiRequest::new(TaskKind::Reasoning, prompt);
    let ai_response = ai_client
        .execute(ai_request)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("LLM error: {e}")))?;
    Ok(ai_response.content)
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn federation_request_rejects_empty_and_bad_repo() {
        let empty = FederationImpactRequest {
            repo: "codeintel".into(),
            paths: vec![],
        };
        assert!(validate_federation_request(&empty).is_err());
        let bad = FederationImpactRequest {
            repo: "repo/name".into(),
            paths: vec!["src/lib.rs".into()],
        };
        assert!(validate_federation_request(&bad).is_err());
        let ok = FederationImpactRequest {
            repo: "codeintel".into(),
            paths: vec!["src/lib.rs".into()],
        };
        assert!(validate_federation_request(&ok).is_ok());
    }

    fn gate(token: &str, names: &[&str]) -> RefreshGate {
        RefreshGate {
            enabled: true,
            token: token.into(),
            allowlist: names.iter().map(|name| (*name).to_string()).collect(),
        }
    }

    #[test]
    fn refresh_rejects_missing_and_wrong_token() {
        let dir = std::env::temp_dir().join(format!("refresh-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let g = gate("secret-token", &["codeintel"]);
        let missing = apply_refresh(&dir, &g, None, "codeintel").unwrap_err();
        assert_eq!(missing.0, StatusCode::UNAUTHORIZED);
        let wrong = apply_refresh(&dir, &g, Some("other-token"), "codeintel").unwrap_err();
        assert_eq!(wrong.0, StatusCode::UNAUTHORIZED);
        assert!(!dir.join("refresh-queue").join("codeintel").exists());

        let unset = RefreshGate {
            enabled: true,
            token: String::new(),
            allowlist: g.allowlist.clone(),
        };
        let unavailable =
            apply_refresh(&dir, &unset, Some("secret-token"), "codeintel").unwrap_err();
        assert_eq!(unavailable.0, StatusCode::SERVICE_UNAVAILABLE);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_accepts_token_with_surrounding_whitespace() {
        let dir = std::env::temp_dir().join(format!("refresh-trim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let g = gate("secret-token\n", &["codeintel"]);
        let queued = apply_refresh(&dir, &g, Some("secret-token"), "codeintel").unwrap();
        assert_eq!(queued, "codeintel");
        assert!(dir.join("refresh-queue").join("codeintel").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_rejects_unknown_repo_without_a_queue_file() {
        let dir = std::env::temp_dir().join(format!("refresh-deny-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let g = gate("secret-token", &["codeintel"]);
        let bad = apply_refresh(&dir, &g, Some("secret-token"), "not-a-repo").unwrap_err();
        assert_eq!(bad.0, StatusCode::BAD_REQUEST);
        let slash = apply_refresh(&dir, &g, Some("secret-token"), "owner/repo").unwrap_err();
        assert_eq!(slash.0, StatusCode::BAD_REQUEST);
        assert!(!dir.join("refresh-queue").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_queues_an_allowlisted_repo() {
        let dir = std::env::temp_dir().join(format!("refresh-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let g = gate("secret-token", &["codeintel"]);
        let name = apply_refresh(&dir, &g, Some("secret-token"), " codeintel ").unwrap();
        assert_eq!(name, "codeintel");
        let queued = std::fs::read_to_string(dir.join("refresh-queue").join("codeintel")).unwrap();
        assert!(queued.ends_with('Z'));
        assert!(queued.contains('T'));
        let again = apply_refresh(&dir, &g, Some("secret-token"), "codeintel").unwrap();
        assert_eq!(again, "codeintel");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
