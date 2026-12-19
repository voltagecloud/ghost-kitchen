//! A minimal in-memory apiserver for one namespace, driving the real
//! `kube::Client` request path (`tower::service_fn`, as `cluster.rs` tests do).
//!
//! It models only what the Sandbox paths touch: Sandbox CRUD with
//! resourceVersion CAS and delete preconditions, a controller that creates
//! the Sandbox's Pod while it is Running, Pods whose agent container runs once
//! their `envFrom` Secret exists (or whose status a test overrides), and
//! Secret create with failure injection.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use http::{Method, Request, Response};
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::ByteString;
use kube::client::Body;
use kube::Client;
use serde_json::{json, Value};

#[derive(Default)]
pub struct State {
    pub sandboxes: BTreeMap<String, Value>,
    pub secrets: BTreeMap<String, Value>,
    /// Pod UIDs by name; Pods are rendered from their Sandbox on read.
    /// Simulate a quota denial before the scheduler sees a Pod.
    pub deny_pod_creation: bool,
    pub pods: BTreeMap<String, String>,
    /// Pod `creationTimestamp`s (RFC 3339) by name; set when the controller
    /// creates the Pod.
    pub pod_created: BTreeMap<String, String>,
    /// Fields that replace the derived agent container status, such as
    /// `restartCount` or `lastState`.
    pub container_status: Option<Value>,
    /// Old Pods left by background GC, returned once before new controller Pods.
    pub lingering_pods: BTreeMap<String, Value>,
    pub rv: u64,
    pub uid: u64,
    /// Fail this many Secret creates with a 500.
    pub fail_secret_creates: usize,
    /// Store the Secret, then fail this many create responses with a 500.
    pub fail_secret_create_responses: usize,
    /// Fail Secret updates before writing, for durable inbox recovery tests.
    pub fail_secret_updates: usize,
    /// Fail this many Secret reads without changing stored values.
    pub fail_secret_reads: usize,
    /// Fail Pod-owned credential Secret creates, leaving recovery journals intact.
    pub fail_binding_secret_creates: usize,
    /// Fail this many Sandbox creates with a 500.
    pub fail_sandbox_creates: usize,
    /// Store the Sandbox, then fail this many create responses with a 500.
    pub fail_sandbox_create_responses: usize,
    /// Answer this many Sandbox patches with a 409 Conflict.
    pub conflict_patches: usize,
    /// Runs once at the start of the next Secret replace: another client's
    /// write landing between this client's read and its replace.
    #[allow(clippy::type_complexity)]
    pub before_secret_update: Option<Box<dyn FnOnce(&mut State) + Send>>,
    /// Runs once at the start of the next Secret create: another client's
    /// create of the same name winning a race.
    #[allow(clippy::type_complexity)]
    pub before_secret_create: Option<Box<dyn FnOnce(&mut State) + Send>>,
    /// Runs once after the next Secret list is read: another client's
    /// write landing between this client's list and its next read.
    #[allow(clippy::type_complexity)]
    pub after_secret_list: Option<Box<dyn FnOnce(&mut State) + Send>>,
    /// Bump this many Sandboxes' resourceVersion just before a delete is
    /// checked, as a concurrent writer would.
    pub touch_before_delete: usize,
    /// A concurrent deploy's Sandbox, stored in place of the next one deleted.
    pub peer_sandbox: Option<Value>,
    /// Every merge patch body received.
    pub patches: Vec<Value>,
    /// Pods created directly, not by a Sandbox, by name.
    pub bare_pods: BTreeMap<String, Value>,
    /// PersistentVolumeClaims by name.
    pub claims: BTreeMap<String, Value>,
    /// Holds the next Sandbox create, before it is applied and without
    /// locking the state, until the sender fires or is dropped: a create
    /// still in flight while other requests proceed.
    pub hold_next_sandbox_create: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Hold the next Pod-owned credential Secret create the same way: a
    /// launch past its admission check whose Secret write is in flight.
    pub hold_next_binding_secret_create: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Deletion as the API server does it: a DELETE of a Sandbox or of a
    /// Sandbox's Pod only sets `deletionTimestamp`; [`State::collect`]
    /// finishes it later. A Pod being deleted still starts once its Secret
    /// exists, as a kubelet can.
    pub deferred_deletion: bool,
    pub deleting_sandboxes: std::collections::BTreeSet<String>,
    pub deleting_pods: std::collections::BTreeSet<String>,
    /// The controller recreates a collected Pod of a Sandbox this many
    /// times, even while the Sandbox is being deleted.
    pub recreate_pods: usize,
    /// Sandboxes already removed whose Pod is still being deleted (a
    /// background cascade): the Pod keeps the Sandbox's template and owner.
    pub orphans: BTreeMap<String, Value>,
    /// Runs once at the start of the next Sandbox DELETE: another client
    /// replacing the Sandbox between this client's read and its delete.
    #[allow(clippy::type_complexity)]
    pub before_sandbox_delete: Option<Box<dyn FnOnce(&mut State) + Send>>,
}

impl State {
    /// Remove the Sandbox `name` but keep its Pod, as a background cascade
    /// can leave it: the Pod outlives its Sandbox until collected.
    pub fn orphan(&mut self, name: &str) {
        if let Some(sandbox) = self.sandboxes.remove(name) {
            self.deleting_sandboxes.remove(name);
            self.orphans.insert(name.into(), sandbox);
        }
    }

    /// One garbage-collection pass of deferred deletions: Pods being
    /// deleted are removed (and maybe recreated); a Sandbox being deleted
    /// in the foreground marks its Pod for deletion, and is removed once it
    /// has no Pod.
    pub fn collect(&mut self) {
        for name in std::mem::take(&mut self.deleting_pods) {
            self.pods.remove(&name);
            self.pod_created.remove(&name);
            self.orphans.remove(&name);
            if self.recreate_pods > 0 && self.sandboxes.contains_key(&name) {
                self.recreate_pods -= 1;
                self.reconcile(&name);
            }
        }
        for name in self.deleting_sandboxes.clone() {
            if self.pods.contains_key(&name) {
                self.deleting_pods.insert(name);
            } else {
                self.sandboxes.remove(&name);
                self.deleting_sandboxes.remove(&name);
            }
        }
    }
}

pub type Shared = Arc<Mutex<State>>;

fn status(code: u16, reason: &str) -> Response<Body> {
    let body = json!({"kind":"Status","apiVersion":"v1","status":"Failure",
        "message":reason,"reason":reason,"code":code});
    Response::builder()
        .status(code)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

fn ok(value: &Value) -> Response<Body> {
    Response::builder()
        .status(200)
        .body(Body::from(serde_json::to_vec(value).unwrap()))
        .unwrap()
}

fn merge(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(target), Value::Object(patch)) => {
            for (key, value) in patch {
                if value.is_null() {
                    target.remove(key);
                } else {
                    merge(target.entry(key.clone()).or_insert(Value::Null), value);
                }
            }
        }
        (target, patch) => *target = patch.clone(),
    }
}

/// One label selector term.
enum Term {
    Exists(String),
    Equals(String, String),
    /// Also matches an object without the label, as the apiserver does.
    NotEquals(String, String),
}

impl Term {
    fn parse(term: &str) -> Self {
        if let Some((k, v)) = term.split_once("!=") {
            Self::NotEquals(k.to_owned(), v.to_owned())
        } else if let Some((k, v)) = term.split_once('=') {
            Self::Equals(k.to_owned(), v.to_owned())
        } else {
            Self::Exists(term.to_owned())
        }
    }

    fn all(terms: &[Self], labels: &Value) -> bool {
        terms.iter().all(|term| match term {
            Self::Exists(k) => labels[k].is_string(),
            Self::Equals(k, v) => labels[k] == **v,
            Self::NotEquals(k, v) => labels[k] != **v,
        })
    }
}

impl State {
    fn next_rv(&mut self) -> String {
        self.rv += 1;
        self.rv.to_string()
    }

    fn next_uid(&mut self, kind: &str) -> String {
        self.uid += 1;
        format!("{kind}-uid-{}", self.uid)
    }

    /// The controller: a Running Sandbox has a Pod; Suspended has none.
    fn reconcile(&mut self, name: &str) {
        let running = self
            .sandboxes
            .get(name)
            .is_some_and(|s| s["spec"]["operatingMode"] == "Running");
        if running && !self.deny_pod_creation && !self.pods.contains_key(name) {
            let uid = self.next_uid("pod");
            self.pods.insert(name.into(), uid);
            self.pod_created
                .insert(name.into(), chrono::Utc::now().to_rfc3339());
        } else if !running {
            self.pods.remove(name);
            self.pod_created.remove(name);
        }
    }

    fn pod(&self, name: &str) -> Option<Value> {
        let uid = self.pods.get(name)?;
        let sandbox = self
            .sandboxes
            .get(name)
            .or_else(|| self.orphans.get(name))?;
        let template = &sandbox["spec"]["podTemplate"];
        let secret = template["spec"]["containers"][0]["envFrom"][0]["secretRef"]["name"]
            .as_str()
            .unwrap_or_default();
        // `envFrom` names the generation's Secret; the container starts once
        // it exists.
        let started = self.secrets.contains_key(secret);
        let state = if started {
            json!({"running": {}})
        } else {
            json!({"waiting": {"reason": "CreateContainerConfigError"}})
        };
        let mut container = json!({
            "name": "agent", "image": "i", "imageID": "", "ready": started,
            "restartCount": 0, "state": state});
        if let Some(Value::Object(fields)) = &self.container_status {
            for (key, value) in fields {
                container[key] = value.clone();
            }
        }
        let deleting = (self.deleting_pods.contains(name)).then_some("2026-01-01T00:00:00Z");
        Some(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {
                "name": name, "uid": uid, "deletionTimestamp": deleting,
                "creationTimestamp": self.pod_created.get(name),
                "labels": template["metadata"]["labels"],
                "annotations": template["metadata"]["annotations"],
                "ownerReferences": [{"apiVersion": "agents.x-k8s.io/v1beta1",
                    "kind": "Sandbox", "name": name,
                    "uid": sandbox["metadata"]["uid"], "controller": true}],
            },
            "spec": template["spec"],
            "status": {"phase": "Pending", "containerStatuses": [container]},
        }))
    }

    fn handle(&mut self, method: &Method, path: &str, body: &[u8]) -> Response<Body> {
        // `k=v`, `k!=v` and `k` (exists) terms only; percent-decoding covers
        // `=`, `!` and `,`.
        let selector: Option<Vec<Term>> = path
            .split_once('?')
            .and_then(|(_, query)| {
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("labelSelector="))
            })
            .map(|raw| {
                raw.replace("%3D", "=")
                    .replace("%21", "!")
                    .replace("%2C", ",")
                    .replace("%2F", "/")
                    .split(',')
                    .map(Term::parse)
                    .collect()
            });
        // Secret lists page by `limit` and an offset `continue` token.
        let query = |key: &str| {
            path.split_once('?').and_then(|(_, query)| {
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
                    .and_then(|value| value.parse::<usize>().ok())
            })
        };
        let (limit, offset) = (query("limit"), query("continue").unwrap_or(0));
        let path = path.split('?').next().unwrap_or_default();
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        match segments.as_slice() {
            ["apis", "agents.x-k8s.io", "v1beta1", "namespaces", namespace, "sandboxes"]
                if method == Method::GET =>
            {
                let items: Vec<Value> = self
                    .sandboxes
                    .values()
                    .filter(|sandbox| {
                        let labels = &sandbox["metadata"]["labels"];
                        sandbox["metadata"]["namespace"] == *namespace
                            && selector
                                .as_ref()
                                .is_none_or(|terms| Term::all(terms, labels))
                    })
                    .cloned()
                    .collect();
                ok(
                    &json!({"apiVersion":"agents.x-k8s.io/v1beta1","kind":"SandboxList","metadata":{},"items":items}),
                )
            }
            ["apis", "agents.x-k8s.io", "v1beta1", "namespaces", namespace, "sandboxes", rest @ ..] => {
                self.sandbox(method, namespace, rest.first().copied(), body)
            }
            ["api", "v1", "namespaces", namespace, "pods"] if method == Method::POST => {
                let mut pod: Value = serde_json::from_slice(body).unwrap();
                let name = pod["metadata"]["name"].as_str().unwrap().to_string();
                if self.bare_pods.contains_key(&name) || self.pods.contains_key(&name) {
                    return status(409, "AlreadyExists");
                }
                pod["metadata"]["namespace"] = (*namespace).into();
                pod["metadata"]["uid"] = self.next_uid("pod").into();
                pod["status"] = json!({"phase": "Pending"});
                self.bare_pods.insert(name, pod.clone());
                ok(&pod)
            }
            ["api", "v1", "namespaces", _, "pods", name] if method == Method::DELETE => {
                // A bare Pod honours a uid precondition, as the API server does.
                let options: Value = serde_json::from_slice(body).unwrap_or_default();
                let wanted = &options["preconditions"]["uid"];
                if let (false, Some(pod)) = (wanted.is_null(), self.bare_pods.get(*name)) {
                    if *wanted != pod["metadata"]["uid"] {
                        return status(409, "Conflict");
                    }
                }
                if let (false, Some(uid)) = (wanted.is_null(), self.pods.get(*name)) {
                    if wanted != uid {
                        return status(409, "Conflict");
                    }
                }
                if self.deferred_deletion && self.pods.contains_key(*name) {
                    self.deleting_pods.insert((*name).to_string());
                    return ok(&json!({"apiVersion":"v1","kind":"Status","status":"Success"}));
                }
                match self.bare_pods.remove(*name) {
                    Some(pod) => ok(&pod),
                    None if self.pods.remove(*name).is_some() => {
                        ok(&json!({"apiVersion":"v1","kind":"Status","status":"Success"}))
                    }
                    None => status(404, "NotFound"),
                }
            }
            ["api", "v1", "namespaces", _, "persistentvolumeclaims"] if method == Method::POST => {
                let mut claim: Value = serde_json::from_slice(body).unwrap();
                let name = claim["metadata"]["name"].as_str().unwrap().to_string();
                if self.claims.contains_key(&name) {
                    return status(409, "AlreadyExists");
                }
                claim["metadata"]["uid"] = self.next_uid("claim").into();
                self.claims.insert(name, claim.clone());
                ok(&claim)
            }
            ["api", "v1", "namespaces", _, "persistentvolumeclaims"] if method == Method::GET => {
                let items: Vec<Value> = self
                    .claims
                    .values()
                    .filter(|claim| match &selector {
                        Some(terms) => Term::all(terms, &claim["metadata"]["labels"]),
                        None => true,
                    })
                    .cloned()
                    .collect();
                ok(
                    &json!({"apiVersion":"v1","kind":"PersistentVolumeClaimList","metadata":{},"items":items}),
                )
            }
            ["api", "v1", "namespaces", _, "persistentvolumeclaims", name] => {
                let found = if method == Method::DELETE {
                    self.claims.remove(*name)
                } else {
                    self.claims.get(*name).cloned()
                };
                match found {
                    Some(claim) => ok(&claim),
                    None => status(404, "NotFound"),
                }
            }
            ["api", "v1", "namespaces", namespace, "pods"] => {
                let names: Vec<String> = self.pods.keys().cloned().collect();
                let bare: Vec<Value> = self
                    .bare_pods
                    .values()
                    .filter(|pod| pod["metadata"]["namespace"] == *namespace)
                    .cloned()
                    .collect();
                let items: Vec<Value> = names
                    .iter()
                    .filter(|name| {
                        self.sandboxes
                            .get(*name)
                            .and_then(|s| s["metadata"]["namespace"].as_str())
                            .is_none_or(|stored| stored == *namespace)
                    })
                    .filter_map(|n| self.pod(n))
                    .chain(bare)
                    .filter(|pod| match &selector {
                        Some(terms) => Term::all(terms, &pod["metadata"]["labels"]),
                        None => true,
                    })
                    .collect();
                ok(
                    &json!({"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":self.rv.to_string()},"items":items}),
                )
            }
            ["api", "v1", "namespaces", _, "pods", name] => {
                match self
                    .lingering_pods
                    .remove(*name)
                    .or_else(|| self.pod(name))
                    .or_else(|| self.bare_pods.get(*name).cloned())
                {
                    Some(pod) => ok(&pod),
                    None => status(404, "NotFound"),
                }
            }
            ["api", "v1", "namespaces", _, "secrets", name] if method == Method::DELETE => {
                let options: Value = serde_json::from_slice(body).unwrap();
                let Some(secret) = self.secrets.get(*name) else {
                    return status(404, "NotFound");
                };
                if options["preconditions"]["uid"] != secret["metadata"]["uid"]
                    || options["preconditions"]["resourceVersion"]
                        != secret["metadata"]["resourceVersion"]
                {
                    return status(409, "Conflict");
                }
                self.secrets.remove(*name);
                ok(&json!({"apiVersion":"v1","kind":"Status","status":"Success"}))
            }
            ["api", "v1", "namespaces", _, "secrets", name] if method == Method::PUT => {
                if let Some(write) = self.before_secret_update.take() {
                    write(self);
                }
                if self.fail_secret_updates > 0 {
                    self.fail_secret_updates -= 1;
                    return status(500, "InternalError");
                }
                let Some(prior) = self.secrets.get(*name) else {
                    return status(404, "NotFound");
                };
                let mut secret: Secret = serde_json::from_slice(body).unwrap();
                if prior["immutable"] == true
                    || secret.metadata.resource_version.as_deref()
                        != prior["metadata"]["resourceVersion"].as_str()
                {
                    return status(409, "Conflict");
                }
                secret.metadata.uid = prior["metadata"]["uid"].as_str().map(str::to_owned);
                secret.metadata.creation_timestamp =
                    serde_json::from_value(prior["metadata"]["creationTimestamp"].clone()).unwrap();
                secret.metadata.resource_version = Some(self.next_rv());
                secret.data.get_or_insert_with(Default::default).extend(
                    secret
                        .string_data
                        .take()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(key, value)| (key, ByteString(value.into_bytes()))),
                );
                let stored = serde_json::to_value(secret).unwrap();
                self.secrets.insert((*name).into(), stored.clone());
                ok(&stored)
            }
            ["api", "v1", "namespaces", _, "secrets", name] => {
                if self.fail_secret_reads > 0 {
                    self.fail_secret_reads -= 1;
                    return status(500, "Unavailable");
                }
                match self.secrets.get(*name) {
                    Some(secret) => ok(secret),
                    None => status(404, "NotFound"),
                }
            }
            ["api", "v1", "namespaces", namespace, "secrets"] if method == Method::GET => {
                let items: Vec<_> = self
                    .secrets
                    .values()
                    .filter(|secret| {
                        let labels = &secret["metadata"]["labels"];
                        secret["metadata"]["namespace"] == *namespace
                            && match &selector {
                                Some(terms) => Term::all(terms, labels),
                                None => labels["buzz.voltage.cloud/mobile-launch"] == "v1",
                            }
                    })
                    .skip(offset)
                    .cloned()
                    .collect();
                let more = limit.filter(|limit| items.len() > *limit);
                let items: Vec<_> = items
                    .into_iter()
                    .take(limit.unwrap_or(usize::MAX))
                    .collect();
                let metadata = match more {
                    Some(limit) => json!({"continue": (offset + limit).to_string()}),
                    None => json!({}),
                };
                if let Some(write) = self.after_secret_list.take() {
                    write(self);
                }
                ok(
                    &json!({"apiVersion":"v1", "kind":"SecretList", "metadata": metadata, "items":items}),
                )
            }
            ["api", "v1", "namespaces", _, "secrets"] if method == Method::POST => {
                if let Some(write) = self.before_secret_create.take() {
                    write(self);
                }
                if self.fail_secret_creates > 0 {
                    self.fail_secret_creates -= 1;
                    return status(500, "InternalError");
                }
                let mut secret: Secret = serde_json::from_slice(body).unwrap();
                if self.fail_binding_secret_creates > 0
                    && secret
                        .metadata
                        .owner_references
                        .as_ref()
                        .is_some_and(|refs| refs.iter().any(|owner| owner.kind == "Pod"))
                {
                    self.fail_binding_secret_creates -= 1;
                    return status(500, "InternalError");
                }
                let name = secret.metadata.name.clone().unwrap();
                if self.secrets.contains_key(&name) {
                    return status(409, "AlreadyExists");
                }
                secret.data = secret.string_data.take().map(|data| {
                    data.into_iter()
                        .map(|(k, v)| (k, ByteString(v.into_bytes())))
                        .collect()
                });
                secret.metadata.resource_version = Some(self.next_rv());
                secret.metadata.uid = Some(self.next_uid("secret"));
                secret.metadata.creation_timestamp = Some(
                    k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(chrono::Utc::now()),
                );
                let stored = serde_json::to_value(&secret).unwrap();
                self.secrets.insert(name, stored.clone());
                if self.fail_secret_create_responses > 0 {
                    self.fail_secret_create_responses -= 1;
                    return status(500, "InternalError");
                }
                ok(&stored)
            }
            _ => status(404, "NotFound"),
        }
    }

    fn sandbox(
        &mut self,
        method: &Method,
        namespace: &str,
        name: Option<&str>,
        body: &[u8],
    ) -> Response<Body> {
        match (method.clone(), name) {
            (Method::GET, Some(name)) => match self.sandboxes.get(name) {
                Some(sandbox) => ok(sandbox),
                None => status(404, "NotFound"),
            },
            (Method::POST, None) => {
                if self.fail_sandbox_creates > 0 {
                    self.fail_sandbox_creates -= 1;
                    return status(500, "InternalError");
                }
                let mut sandbox: Value = serde_json::from_slice(body).unwrap();
                sandbox["metadata"]["namespace"] = namespace.into();
                let name = sandbox["metadata"]["name"].as_str().unwrap().to_string();
                if self.sandboxes.contains_key(&name) {
                    return status(409, "AlreadyExists");
                }
                sandbox["metadata"]["uid"] = self.next_uid("sandbox").into();
                sandbox["metadata"]["resourceVersion"] = self.next_rv().into();
                self.sandboxes.insert(name.clone(), sandbox.clone());
                self.reconcile(&name);
                if self.fail_sandbox_create_responses > 0 {
                    self.fail_sandbox_create_responses -= 1;
                    return status(500, "InternalError");
                }
                ok(&sandbox)
            }
            (Method::PUT, Some(name)) => {
                let mut sandbox: Value = serde_json::from_slice(body).unwrap();
                let Some(current) = self.sandboxes.get(name) else {
                    return status(404, "NotFound");
                };
                if current["metadata"]["resourceVersion"] != sandbox["metadata"]["resourceVersion"]
                {
                    return status(409, "Conflict");
                }
                sandbox["metadata"]["resourceVersion"] = self.next_rv().into();
                self.sandboxes.insert(name.into(), sandbox.clone());
                self.reconcile(name);
                ok(&sandbox)
            }
            (Method::PATCH, Some(name)) => {
                let patch: Value = serde_json::from_slice(body).unwrap();
                self.patches.push(patch.clone());
                if self.conflict_patches > 0 {
                    self.conflict_patches -= 1;
                    return status(409, "Conflict");
                }
                let rv = self.next_rv();
                let Some(current) = self.sandboxes.get_mut(name) else {
                    return status(404, "NotFound");
                };
                let expected = &patch["metadata"]["resourceVersion"];
                if !expected.is_null() && *expected != current["metadata"]["resourceVersion"] {
                    return status(409, "Conflict");
                }
                merge(current, &patch);
                current["metadata"]["resourceVersion"] = rv.into();
                let updated = current.clone();
                self.reconcile(name);
                ok(&updated)
            }
            (Method::DELETE, Some(name)) => {
                if let Some(replace) = self.before_sandbox_delete.take() {
                    replace(self);
                }
                let options: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                if self.touch_before_delete > 0 && self.sandboxes.contains_key(name) {
                    self.touch_before_delete -= 1;
                    let rv = self.next_rv();
                    self.sandboxes.get_mut(name).unwrap()["metadata"]["resourceVersion"] =
                        rv.into();
                }
                let Some(current) = self.sandboxes.get(name) else {
                    return status(404, "NotFound");
                };
                let pre = &options["preconditions"];
                for (field, key) in [("uid", "uid"), ("resourceVersion", "resourceVersion")] {
                    if !pre[field].is_null() && pre[field] != current["metadata"][key] {
                        return status(409, "Conflict");
                    }
                }
                if self.deferred_deletion {
                    let deleting = self.sandboxes.get_mut(name).unwrap();
                    if deleting["metadata"]["deletionTimestamp"].is_null() {
                        deleting["metadata"]["deletionTimestamp"] = "2026-01-01T00:00:00Z".into();
                    }
                    let deleting = deleting.clone();
                    self.deleting_sandboxes.insert(name.into());
                    return ok(&deleting);
                }
                let removed = self.sandboxes.remove(name).unwrap();
                self.pods.remove(name);
                if let Some(mut peer) = self.peer_sandbox.take() {
                    peer["metadata"]["uid"] = self.next_uid("sandbox").into();
                    peer["metadata"]["resourceVersion"] = self.next_rv().into();
                    self.sandboxes.insert(name.into(), peer);
                    self.reconcile(name);
                }
                ok(&removed)
            }
            _ => status(405, "MethodNotAllowed"),
        }
    }
}

/// A client backed by `state`.
pub fn client(state: &Shared) -> Client {
    let state = Arc::clone(state);
    let service = tower::service_fn(move |request: Request<Body>| {
        let state = Arc::clone(&state);
        async move {
            let (parts, body) = request.into_parts();
            // The fake reconciles synchronously. Pending Pods have no further events.
            if parts.uri.path().ends_with("/pods")
                && parts.uri.query().is_some_and(|q| q.contains("watch=true"))
            {
                return std::future::pending().await;
            }
            let bytes = http_body_util::BodyExt::collect(body)
                .await
                .map(|b| b.to_bytes().to_vec())
                .unwrap_or_default();
            let creates_sandbox = parts.method == Method::POST
                && parts.uri.path().ends_with("/sandboxes")
                && parts.uri.path().starts_with("/apis/agents.x-k8s.io/");
            let creates_binding = parts.method == Method::POST
                && parts.uri.path().ends_with("/secrets")
                && serde_json::from_slice::<Value>(&bytes).is_ok_and(|secret| {
                    secret["metadata"]["ownerReferences"]
                        .as_array()
                        .is_some_and(|refs| refs.iter().any(|owner| owner["kind"] == "Pod"))
                });
            let hold = if creates_sandbox {
                state.lock().unwrap().hold_next_sandbox_create.take()
            } else if creates_binding {
                state.lock().unwrap().hold_next_binding_secret_create.take()
            } else {
                None
            };
            if let Some(hold) = hold {
                let _ = hold.await;
            }
            let response =
                state
                    .lock()
                    .unwrap()
                    .handle(&parts.method, &parts.uri.to_string(), &bytes);
            Ok::<_, std::convert::Infallible>(response)
        }
    });
    Client::new(service, "agents")
}
