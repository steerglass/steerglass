use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::api::core::v1::{Namespace, Node, Pod};
use kube::api::{Api, ApiResource, DeleteParams, DynamicObject, ListParams, Patch, PatchParams, PostParams};
use kube::discovery::{Discovery, Scope};
use kube::core::GroupVersionKind;
use kube::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::State;

use crate::error::{Error, Result};
use crate::kubeconfig::{LoadReport, Settings};
use crate::state::{AppState, KindRef};

const FIELD_MANAGER: &str = "steerglass";

pub fn dyn_api(client: Client, kind: &KindRef, namespace: Option<&str>) -> Api<DynamicObject> {
    let ar = kind.api_resource();
    match (kind.namespaced, namespace.filter(|n| !n.is_empty())) {
        (true, Some(ns)) => Api::namespaced_with(client, ns, &ar),
        _ => Api::all_with(client, &ar),
    }
}

// ---------------------------------------------------------------- contexts

#[tauri::command]
pub fn list_contexts(state: State<'_, AppState>) -> LoadReport {
    state.report.read().clone()
}

#[tauri::command]
pub fn reload_contexts(state: State<'_, AppState>) -> LoadReport {
    state.reload()
}

/// Reads the kubeconfig again if its files changed (a recreated minikube or kind cluster). True if
/// it did: the UI then reloads the contexts and reconnects.
#[tauri::command]
pub fn reload_if_changed(state: State<'_, AppState>) -> bool {
    state.reload_if_changed()
}

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Settings {
    state.settings.read().clone()
}

#[tauri::command]
pub fn update_settings(state: State<'_, AppState>, mut settings: Settings) -> Result<LoadReport> {
    // The AI settings have their own command (changing them must not reload the clusters).
    settings.ai = state.settings.read().ai.clone();
    *state.settings.write() = settings;
    state.save_settings()?;
    Ok(state.reload())
}

/// Remembers access to a user-picked file or folder (needed inside the macOS sandbox).
/// Files are also added as kubeconfig sources.
#[tauri::command]
pub fn grant_access(state: State<'_, AppState>, path: String) -> Result<LoadReport> {
    use base64::Engine;
    let data = crate::sandbox::create(&path).map_err(Error::Msg)?;
    {
        let mut s = state.settings.write();
        if !data.is_empty() {
            s.bookmarks.insert(path.clone(), base64::engine::general_purpose::STANDARD.encode(data));
        }
        let p = std::path::PathBuf::from(&path);
        if p.is_file() && !s.extra_kubeconfigs.contains(&p) {
            s.extra_kubeconfigs.push(p);
        }
    }
    state.save_settings()?;
    Ok(state.reload())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Environment {
    pub sandboxed: bool,
    pub kube_dir: Option<String>,
}

#[tauri::command]
pub fn environment() -> Environment {
    Environment {
        sandboxed: crate::sandbox::is_sandboxed(),
        kube_dir: crate::kubeconfig::kube_dir().map(|p| p.display().to_string()),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterSummary {
    pub version: String,
    pub platform: String,
    pub nodes: usize,
    pub nodes_ready: usize,
    pub pods: Option<i64>,
    pub namespaces: Option<usize>,
    pub latency_ms: u128,
}

/// Node count and how many are Ready. Reads the server-side table (a few bytes per node) rather than
/// the full Node objects, which list every cached image and weigh tens of KB each.
async fn node_counts(client: &Client) -> Result<(usize, usize)> {
    let req = http::Request::get("/api/v1/nodes?includeObject=None")
        .header(http::header::ACCEPT, "application/json;as=Table;v=v1;g=meta.k8s.io, application/json")
        .body(Vec::new())
        .map_err(|e| Error::msg(e.to_string()))?;
    let table: serde_json::Value = client.request(req).await?;
    let status_col = table["columnDefinitions"]
        .as_array()
        .and_then(|cols| cols.iter().position(|c| c["name"] == "Status"));
    let (Some(col), Some(rows)) = (status_col, table["rows"].as_array()) else {
        // Not a Table (very old or unusual API servers): count from the full objects.
        let list = Api::<Node>::all(client.clone()).list(&ListParams::default()).await?;
        let ready = list
            .items
            .iter()
            .filter(|n| {
                n.status
                    .as_ref()
                    .and_then(|s| s.conditions.as_ref())
                    .is_some_and(|cs| cs.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
            })
            .count();
        return Ok((list.items.len(), ready));
    };
    // Status reads "Ready", "Ready,SchedulingDisabled", "NotReady", …
    let ready = rows
        .iter()
        .filter(|r| r["cells"][col].as_str().is_some_and(|s| s.split(',').any(|p| p == "Ready")))
        .count();
    Ok((rows.len(), ready))
}

/// What needs attention in a cluster (see [`crate::health::quick`]).
#[tauri::command]
pub async fn cluster_issues(state: State<'_, AppState>, context: String) -> Result<Vec<crate::health::Issue>> {
    let fut = async {
        let client = state.client(&context).await?;
        crate::health::quick(&client).await
    };
    match tokio::time::timeout(Duration::from_secs(30), fut).await {
        Ok(r) => r,
        Err(_) => Err(Error::msg("timed out")),
    }
}

/// Every resource kind checked for problems, custom resources included (see [`crate::health::scan`]).
#[tauri::command]
pub async fn cluster_scan(state: State<'_, AppState>, context: String) -> Result<crate::health::Scan> {
    match tokio::time::timeout(Duration::from_secs(120), crate::health::scan(&state, &context)).await {
        Ok(r) => r,
        Err(_) => Err(Error::msg("the scan timed out")),
    }
}

/// Lightweight health probe used by the multi-cluster overview.
#[tauri::command]
pub async fn cluster_summary(state: State<'_, AppState>, context: String) -> Result<ClusterSummary> {
    let fut = async {
        let client = state.client(&context).await?;
        let started = std::time::Instant::now();
        let info = client.apiserver_version().await?;
        let latency_ms = started.elapsed().as_millis();
        crate::timing("first cluster reachable");

        let pods_api: Api<Pod> = Api::all(client.clone());
        let ns_api: Api<Namespace> = Api::all(client.clone());
        let all = ListParams::default();
        let one = ListParams::default().limit(1);
        let (nodes, pods, nss) = tokio::join!(node_counts(&client), pods_api.list_metadata(&one), ns_api.list_metadata(&all));
        let (nodes_total, nodes_ready) = nodes.unwrap_or((0, 0));
        let pods = pods
            .ok()
            .map(|l| l.metadata.remaining_item_count.unwrap_or(0) + l.items.len() as i64);
        Ok::<_, Error>(ClusterSummary {
            version: info.git_version,
            platform: info.platform,
            nodes: nodes_total,
            nodes_ready,
            pods,
            namespaces: nss.ok().map(|l| l.items.len()),
            latency_ms,
        })
    };
    match tokio::time::timeout(Duration::from_secs(20), fut).await {
        Ok(r) => {
            if r.is_err() {
                // Drop a possibly broken client (expired credentials, etc.) so the next try reconnects.
                state.forget_client(&context);
            }
            r
        }
        Err(_) => {
            state.forget_client(&context);
            Err(Error::msg("timed out connecting to the cluster"))
        }
    }
}

#[tauri::command]
pub async fn list_namespaces(state: State<'_, AppState>, context: String) -> Result<Vec<String>> {
    let client = state.client(&context).await?;
    let api: Api<Namespace> = Api::all(client);
    match api.list_metadata(&ListParams::default()).await {
        Ok(list) => {
            let mut names: Vec<String> = list.items.into_iter().filter_map(|n| n.metadata.name).collect();
            names.sort();
            Ok(names)
        }
        // Users with namespace-scoped RBAC can't list namespaces: fall back to the context default.
        Err(kube::Error::Api(s)) if s.code == 403 => {
            Ok(state.default_namespace(&context).into_iter().collect())
        }
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------- discovery

async fn run_discovery(client: Client) -> Result<Vec<KindRef>> {
    let discovery = match Discovery::new(client.clone()).run_aggregated().await {
        Ok(d) => d,
        Err(_) => Discovery::new(client).run().await?,
    };
    let mut out = Vec::new();
    for group in discovery.groups() {
        for (ar, caps) in group.recommended_resources() {
            if !caps.supports_operation("list") || !caps.supports_operation("watch") {
                continue;
            }
            out.push(KindRef {
                group: ar.group.clone(),
                version: ar.version.clone(),
                kind: ar.kind.clone(),
                plural: ar.plural.clone(),
                namespaced: matches!(caps.scope, Scope::Namespaced),
                verbs: caps.operations.clone(),
            });
        }
    }
    // Prefer the core events API over events.k8s.io: it is what kubectl shows by default.
    out.retain(|k| !(k.group == "events.k8s.io" && k.kind == "Event"));
    out.sort_by(|a, b| a.kind.cmp(&b.kind).then(a.group.cmp(&b.group)));
    Ok(out)
}

pub async fn kinds_for(state: &AppState, context: &str, refresh: bool) -> Result<Arc<Vec<KindRef>>> {
    if !refresh && let Some(k) = state.discovery.lock().get(context) {
        return Ok(k.clone());
    }
    let client = state.client(context).await?;
    let kinds = Arc::new(run_discovery(client).await?);
    state.discovery.lock().insert(context.to_string(), kinds.clone());
    Ok(kinds)
}

#[tauri::command]
pub async fn discover(state: State<'_, AppState>, context: String, refresh: Option<bool>) -> Result<Vec<KindRef>> {
    Ok(kinds_for(&state, &context, refresh.unwrap_or(false)).await?.as_ref().clone())
}

// ---------------------------------------------------------------- objects

fn clean(mut v: Value) -> Value {
    if let Some(meta) = v.get_mut("metadata").and_then(|m| m.as_object_mut()) {
        meta.remove("managedFields");
    }
    v
}

#[tauri::command]
pub async fn get_object(
    state: State<'_, AppState>,
    context: String,
    kind: KindRef,
    namespace: Option<String>,
    name: String,
) -> Result<Value> {
    let api = dyn_api(state.client(&context).await?, &kind, namespace.as_deref());
    let obj = api.get(&name).await?;
    Ok(clean(serde_json::to_value(obj)?))
}

#[tauri::command]
pub async fn get_yaml(
    state: State<'_, AppState>,
    context: String,
    kind: KindRef,
    namespace: Option<String>,
    name: String,
) -> Result<String> {
    let v = get_object(state, context, kind, namespace, name).await?;
    Ok(serde_yaml::to_string(&v)?)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Saved {
    yaml: String,
    /// Edits Kubernetes ignored: fields under `status`, which only the cluster writes.
    ignored: Vec<IgnoredEdit>,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IgnoredEdit {
    path: String,
    /// The `spec` field of the same name, when there is one: where the change belongs.
    spec_path: Option<String>,
}

/// Replaces an object with the edited YAML (optimistic concurrency via resourceVersion).
/// `original` is the YAML the editor loaded, used to tell which `status` fields were edited.
#[tauri::command]
pub async fn replace_yaml(
    state: State<'_, AppState>,
    context: String,
    kind: KindRef,
    namespace: Option<String>,
    name: String,
    yaml: String,
    original: Option<String>,
) -> Result<Saved> {
    let value: Value = serde_yaml::from_str(&yaml)?;
    let ignored = original
        .and_then(|o| serde_yaml::from_str::<Value>(&o).ok())
        .map(|o| ignored_status_edits(&o, &value))
        .unwrap_or_default();
    let obj: DynamicObject = serde_json::from_value(value)?;
    if obj.metadata.name.as_deref() != Some(name.as_str()) {
        return Err(Error::msg("metadata.name cannot be changed"));
    }
    let api = dyn_api(state.client(&context).await?, &kind, namespace.as_deref());
    let saved = api.replace(&name, &PostParams { field_manager: Some(FIELD_MANAGER.into()), ..Default::default() }, &obj).await?;
    Ok(Saved { yaml: serde_yaml::to_string(&clean(serde_json::to_value(saved)?))?, ignored })
}

/// The `status` fields that differ between the loaded and the edited object.
fn ignored_status_edits(original: &Value, edited: &Value) -> Vec<IgnoredEdit> {
    let mut paths = Vec::new();
    diff_paths(original.get("status").unwrap_or(&Value::Null), edited.get("status").unwrap_or(&Value::Null), "status", &mut paths);
    paths
        .into_iter()
        .map(|path| {
            // status.replicas -> spec.replicas, when spec has that field (only plain object keys).
            let rest = &path["status".len()..];
            let spec_path = (!rest.is_empty() && !rest.contains('['))
                .then(|| format!("spec{rest}"))
                .filter(|p| edited.pointer(&format!("/{}", p.replace('.', "/"))).is_some());
            IgnoredEdit { path, spec_path }
        })
        .collect()
}

fn diff_paths(a: &Value, b: &Value, path: &str, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let mut keys: Vec<&String> = x.keys().chain(y.keys().filter(|k| !x.contains_key(*k))).collect();
            keys.sort();
            for k in keys {
                diff_paths(x.get(k).unwrap_or(&Value::Null), y.get(k).unwrap_or(&Value::Null), &format!("{path}.{k}"), out);
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (p, q)) in x.iter().zip(y).enumerate() {
                diff_paths(p, q, &format!("{path}[{i}]"), out);
            }
        }
        _ if a != b => out.push(path.to_string()),
        _ => {}
    }
}

/// Server-side applies one or more YAML documents (like `kubectl apply`).
#[tauri::command]
pub async fn apply_manifest(
    state: State<'_, AppState>,
    context: String,
    yaml: String,
    default_namespace: Option<String>,
) -> Result<Vec<String>> {
    let kinds = kinds_for(&state, &context, false).await?;
    let client = state.client(&context).await?;
    let mut applied = Vec::new();
    let docs = serde_yaml::Deserializer::from_str(&yaml)
        .map(Value::deserialize)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for value in docs.into_iter().filter(|v| !v.is_null()) {
        let api_version = value.get("apiVersion").and_then(|v| v.as_str()).unwrap_or_default();
        let kind_name = value.get("kind").and_then(|v| v.as_str()).unwrap_or_default();
        let (group, version) = match api_version.split_once('/') {
            Some((g, v)) => (g, v),
            None => ("", api_version),
        };
        let kind = kinds
            .iter()
            .find(|k| k.group == group && k.kind == kind_name)
            .cloned()
            .map(|mut k| {
                k.version = version.to_string();
                k
            })
            .ok_or_else(|| Error::msg(format!("unknown resource type {api_version}/{kind_name}")))?;
        let obj: DynamicObject = serde_json::from_value(value)?;
        let name = obj.metadata.name.clone().ok_or_else(|| Error::msg("metadata.name is required"))?;
        let ns = obj.metadata.namespace.clone().or_else(|| default_namespace.clone());
        let api = dyn_api(client.clone(), &kind, ns.as_deref().or(Some("default")));
        api.patch(&name, &PatchParams::apply(FIELD_MANAGER).force(), &Patch::Apply(&obj)).await?;
        applied.push(format!("{}/{}", kind.kind.to_lowercase(), name));
    }
    Ok(applied)
}

#[tauri::command]
pub async fn delete_object(
    state: State<'_, AppState>,
    context: String,
    kind: KindRef,
    namespace: Option<String>,
    name: String,
    force: Option<bool>,
) -> Result<()> {
    let api = dyn_api(state.client(&context).await?, &kind, namespace.as_deref());
    let dp = if force.unwrap_or(false) {
        DeleteParams { grace_period_seconds: Some(0), ..Default::default() }
    } else {
        DeleteParams::default()
    };
    api.delete(&name, &dp).await?;
    Ok(())
}

/// One object of a bulk delete: all of them share the kind of the table they were picked in.
#[derive(Debug, Clone, Deserialize)]
pub struct DeleteTarget {
    pub context: String,
    pub namespace: Option<String>,
    pub name: String,
}

/// At most this many deletes in flight per cluster, so a big selection doesn't flood an API server.
const DELETE_PARALLEL: usize = 8;

/// Deletes many objects, clusters in parallel. Returns one entry per target, in order: `None` when
/// it was deleted (or was already gone), else the error. One failure never stops the others.
#[tauri::command]
pub async fn delete_objects(
    state: State<'_, AppState>,
    kind: KindRef,
    items: Vec<DeleteTarget>,
    force: Option<bool>,
) -> Result<Vec<Option<String>>> {
    use futures::stream::{self, StreamExt};
    use std::collections::BTreeMap;

    let dp = if force.unwrap_or(false) {
        DeleteParams { grace_period_seconds: Some(0), ..Default::default() }
    } else {
        DeleteParams::default()
    };
    let mut by_ctx: BTreeMap<String, Vec<(usize, Option<String>, String)>> = BTreeMap::new();
    for (i, t) in items.iter().enumerate() {
        by_ctx.entry(t.context.clone()).or_default().push((i, t.namespace.clone(), t.name.clone()));
    }
    let mut tasks = Vec::new();
    for (ctx, targets) in by_ctx {
        let client = state.client(&ctx).await;
        let (kind, dp) = (kind.clone(), dp.clone());
        tasks.push(async move {
            let client = match client {
                Ok(c) => c,
                Err(e) => {
                    let msg = e.to_string();
                    return targets.into_iter().map(|(i, _, _)| (i, Some(msg.clone()))).collect::<Vec<_>>();
                }
            };
            stream::iter(targets)
                .map(move |(i, ns, name)| {
                    let api = dyn_api(client.clone(), &kind, ns.as_deref());
                    let dp = dp.clone();
                    async move {
                        match api.delete(&name, &dp).await {
                            Ok(_) => (i, None),
                            // Gone already (deleted by its controller or by someone else): that's what was asked.
                            Err(kube::Error::Api(e)) if e.code == 404 => (i, None),
                            Err(e) => (i, Some(Error::from(e).to_string())),
                        }
                    }
                })
                .buffer_unordered(DELETE_PARALLEL)
                .collect::<Vec<_>>()
                .await
        });
    }
    let mut out = vec![None; items.len()];
    for (i, r) in futures::future::join_all(tasks).await.into_iter().flatten() {
        out[i] = r;
    }
    Ok(out)
}

async fn merge_patch(state: &AppState, context: &str, kind: &KindRef, namespace: Option<&str>, name: &str, patch: Value) -> Result<()> {
    let api = dyn_api(state.client(context).await?, kind, namespace);
    api.patch(name, &PatchParams { field_manager: Some(FIELD_MANAGER.into()), ..Default::default() }, &Patch::Merge(&patch))
        .await?;
    Ok(())
}

#[tauri::command]
pub async fn scale(
    state: State<'_, AppState>,
    context: String,
    kind: KindRef,
    namespace: Option<String>,
    name: String,
    replicas: i32,
) -> Result<()> {
    merge_patch(&state, &context, &kind, namespace.as_deref(), &name, json!({"spec": {"replicas": replicas}})).await
}

/// Equivalent to `kubectl rollout restart`.
#[tauri::command]
pub async fn rollout_restart(
    state: State<'_, AppState>,
    context: String,
    kind: KindRef,
    namespace: Option<String>,
    name: String,
) -> Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    let patch = json!({"spec": {"template": {"metadata": {"annotations": {"kubectl.kubernetes.io/restartedAt": now}}}}});
    merge_patch(&state, &context, &kind, namespace.as_deref(), &name, patch).await
}

#[tauri::command]
pub async fn set_cordon(state: State<'_, AppState>, context: String, name: String, cordon: bool) -> Result<()> {
    let kind = KindRef {
        group: String::new(),
        version: "v1".into(),
        kind: "Node".into(),
        plural: "nodes".into(),
        namespaced: false,
        verbs: vec![],
    };
    merge_patch(&state, &context, &kind, None, &name, json!({"spec": {"unschedulable": cordon}})).await
}

#[tauri::command]
pub async fn suspend_cronjob(
    state: State<'_, AppState>,
    context: String,
    namespace: String,
    name: String,
    suspend: bool,
) -> Result<()> {
    let kind = KindRef {
        group: "batch".into(),
        version: "v1".into(),
        kind: "CronJob".into(),
        plural: "cronjobs".into(),
        namespaced: true,
        verbs: vec![],
    };
    merge_patch(&state, &context, &kind, Some(&namespace), &name, json!({"spec": {"suspend": suspend}})).await
}

/// Name for a Job started by hand: `<cronjob>-manual-<5 base-36 digits>`, at most 63 characters.
fn manual_job_name(cronjob: &str, millis: i64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut n = millis.unsigned_abs();
    let mut suffix = [b'0'; 5];
    for c in suffix.iter_mut().rev() {
        *c = DIGITS[(n % 36) as usize];
        n /= 36;
    }
    let base: String = cronjob.chars().take(63 - "-manual-".len() - 5).collect();
    format!("{}-manual-{}", base.trim_end_matches(['-', '.']), std::str::from_utf8(&suffix).unwrap())
}

/// The Job a CronJob would start, built from its jobTemplate. Like `kubectl create job --from=cronjob/<name>`.
fn job_from_cronjob(cronjob: &Value, name: &str) -> Result<Value> {
    let template = cronjob.pointer("/spec/jobTemplate").ok_or_else(|| Error::msg("The CronJob has no jobTemplate"))?;
    let meta = template.get("metadata").cloned().unwrap_or_else(|| json!({}));
    let mut annotations = meta.get("annotations").cloned().unwrap_or_else(|| json!({}));
    annotations["cronjob.kubernetes.io/instantiate"] = json!("manual");
    Ok(json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": name,
            "namespace": cronjob.pointer("/metadata/namespace"),
            "labels": meta.get("labels").cloned().unwrap_or_else(|| json!({})),
            "annotations": annotations,
            "ownerReferences": [{
                "apiVersion": "batch/v1",
                "kind": "CronJob",
                "name": cronjob.pointer("/metadata/name"),
                "uid": cronjob.pointer("/metadata/uid"),
                "controller": true,
            }],
        },
        "spec": template.get("spec").cloned().unwrap_or_else(|| json!({})),
    }))
}

/// Starts a Job from a CronJob now, outside its schedule. Returns the Job's name.
#[tauri::command]
pub async fn trigger_cronjob(state: State<'_, AppState>, context: String, namespace: String, name: String) -> Result<String> {
    let client = state.client(&context).await?;
    let cronjobs: Api<DynamicObject> = Api::namespaced_with(client.clone(), &namespace, &ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk("batch", "v1", "CronJob"), "cronjobs"));
    let cronjob = serde_json::to_value(cronjobs.get(&name).await?)?;
    let job_name = manual_job_name(&name, chrono::Utc::now().timestamp_millis());
    let job: DynamicObject = serde_json::from_value(job_from_cronjob(&cronjob, &job_name)?)?;
    let jobs: Api<DynamicObject> = Api::namespaced_with(client, &namespace, &ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk("batch", "v1", "Job"), "jobs"));
    jobs.create(&PostParams { field_manager: Some(FIELD_MANAGER.into()), ..Default::default() }, &job).await?;
    Ok(job_name)
}


#[cfg(test)]
mod status_edit_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn manual_job_names() {
        assert_eq!(manual_job_name("backup", 0), "backup-manual-00000");
        let long = "a".repeat(52);
        let n = manual_job_name(&long, 1_764_000_000_000);
        assert_eq!(n.len(), 63);
        assert!(n.starts_with(&"a".repeat(50)));
        assert_eq!(manual_job_name(&format!("{}-b", "x".repeat(49)), 0), format!("{}-manual-00000", "x".repeat(49)));
    }

    #[test]
    fn job_from_cronjob_copies_the_template() {
        let cj = json!({"metadata": {"name": "backup", "namespace": "ops", "uid": "u1"},
            "spec": {"jobTemplate": {"metadata": {"labels": {"app": "b"}}, "spec": {"backoffLimit": 1, "template": {"spec": {"containers": []}}}}}});
        let job = job_from_cronjob(&cj, "backup-manual-00000").unwrap();
        assert_eq!(job["metadata"]["namespace"], "ops");
        assert_eq!(job["metadata"]["labels"]["app"], "b");
        assert_eq!(job["metadata"]["annotations"]["cronjob.kubernetes.io/instantiate"], "manual");
        assert_eq!(job["metadata"]["ownerReferences"][0]["uid"], "u1");
        assert_eq!(job["spec"]["backoffLimit"], 1);
    }

    #[test]
    fn finds_status_edits_and_the_matching_spec_field() {
        let original = json!({"spec": {"replicas": 3}, "status": {"replicas": 3, "readyReplicas": 3, "conditions": [{"type": "Available"}]}});
        let edited = json!({"spec": {"replicas": 3}, "status": {"replicas": 5, "readyReplicas": 3, "conditions": [{"type": "Ready"}]}});
        assert_eq!(
            ignored_status_edits(&original, &edited),
            vec![
                IgnoredEdit { path: "status.conditions[0].type".into(), spec_path: None },
                IgnoredEdit { path: "status.replicas".into(), spec_path: Some("spec.replicas".into()) },
            ]
        );
    }

    #[test]
    fn spec_edits_are_not_reported() {
        let original = json!({"spec": {"replicas": 3}, "status": {"replicas": 3}});
        let edited = json!({"spec": {"replicas": 5}, "status": {"replicas": 3}});
        assert!(ignored_status_edits(&original, &edited).is_empty());
    }
}

/// True in builds for the Mac App Store, which updates the app itself.
#[tauri::command]
pub fn app_store_build() -> bool {
    cfg!(feature = "appstore")
}
