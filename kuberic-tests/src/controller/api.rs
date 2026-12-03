use std::{
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    sync::{Arc, Mutex},
};

use http::{Method, Request, Response};
use kube::{client::Body, Client};
use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Set,
    Pod,
    ConfigMap,
    Service,
    EndpointSlice,
    ServiceAccount,
    Role,
    RoleBinding,
}

impl Kind {
    fn kind(self) -> &'static str {
        match self {
            Self::Set => "KubericSet",
            Self::Pod => "Pod",
            Self::ConfigMap => "ConfigMap",
            Self::Service => "Service",
            Self::EndpointSlice => "EndpointSlice",
            Self::ServiceAccount => "ServiceAccount",
            Self::Role => "Role",
            Self::RoleBinding => "RoleBinding",
        }
    }
    fn version(self) -> &'static str {
        match self {
            Self::Set => "operator.kuberic.io/v1alpha2",
            Self::EndpointSlice => "discovery.k8s.io/v1",
            Self::Role | Self::RoleBinding => "rbac.authorization.k8s.io/v1",
            _ => "v1",
        }
    }
}

type Key = (String, Kind, String);

struct PausedWrite {
    key: Key,
    arrived: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

#[derive(Default)]
struct Store {
    objects: BTreeMap<Key, Value>,
    revision: u64,
    unsupported: Option<String>,
    conflict: Option<(Kind, bool)>,
    fail_response: Option<(Kind, bool)>,
    lose_response: Option<(Kind, bool)>,
    delete_conflict: Option<Kind>,
    lose_delete_response: Option<Kind>,
    deletes: Vec<(Kind, String, String, Option<i64>)>,
    fm_service_ip: Option<String>,
    paused_write: Option<PausedWrite>,
    fail_read: Option<Kind>,
    changed: Arc<Notify>,
    events: VecDeque<(u64, Key, Value)>,
    watch_requests: Vec<String>,
    watch_error: Option<u16>,
    read_failure: Option<u16>,
    failed_reads: usize,
}

impl Store {
    fn event(&mut self, key: &Key, kind: &str, mut object: Value) {
        if key.1 == Kind::Set {
            object["metadata"]["resourceVersion"] = json!(self.revision.to_string());
            self.events.push_back((
                self.revision,
                key.clone(),
                json!({"type": kind, "object": object}),
            ));
            if self.events.len() > 256 {
                self.events.pop_front();
            }
            self.changed.notify_waiters();
        }
    }

    fn insert(&mut self, key: Key, object: Value) {
        let kind = if self.objects.contains_key(&key) {
            "MODIFIED"
        } else {
            "ADDED"
        };
        self.event(&key, kind, object.clone());
        self.objects.insert(key, object);
    }

    fn remove(&mut self, key: &Key) {
        if let Some(object) = self.objects.remove(key) {
            self.event(key, "DELETED", object);
        }
    }

    fn revision(&mut self) -> Value {
        self.revision += 1;
        json!(self.revision.to_string())
    }
    fn unsupported(&mut self, reason: impl Into<String>) -> Failure {
        let reason = reason.into();
        self.unsupported.get_or_insert_with(|| reason.clone());
        Failure(501, "NotImplemented", reason)
    }
}

#[derive(Clone, Default)]
pub struct MockApi {
    store: Arc<Mutex<Store>>,
}

impl MockApi {
    pub fn set_read_failure(&self, code: Option<u16>) {
        let mut store = self.store.lock().unwrap();
        store.read_failure = code;
        store.changed.notify_waiters();
    }

    pub fn failed_reads(&self) -> usize {
        self.store.lock().unwrap().failed_reads
    }

    pub fn watch_requests(&self) -> Vec<String> {
        self.store.lock().unwrap().watch_requests.clone()
    }

    pub fn fail_next_watch(&self, code: u16) {
        let mut store = self.store.lock().unwrap();
        store.watch_error = Some(code);
        store.changed.notify_waiters();
    }

    pub fn stale_watch(&self, namespace: &str, name: &str, object: Value) {
        let mut store = self.store.lock().unwrap();
        store.revision();
        store.event(
            &(namespace.into(), Kind::Set, name.into()),
            "MODIFIED",
            object,
        );
    }

    pub fn fail_next_read(&self, kind: Kind) {
        self.store.lock().unwrap().fail_read = Some(kind);
    }

    pub fn pause_next_write(
        &self,
        namespace: &str,
        kind: Kind,
        name: &str,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived, waiting) = oneshot::channel();
        let (resume, paused) = oneshot::channel();
        let mut store = self.store.lock().unwrap();
        assert!(
            store.paused_write.is_none(),
            "another write is already paused"
        );
        store.paused_write = Some(PausedWrite {
            key: (namespace.into(), kind, name.into()),
            arrived,
            resume: paused,
        });
        (waiting, resume)
    }

    pub fn set_fm_service_ip(&self, ip: String) {
        self.store.lock().unwrap().fm_service_ip = Some(ip);
    }
    pub fn client(&self, namespace: &str) -> Client {
        self.scoped_client(namespace, None)
    }

    pub fn node_client(&self, namespace: &str, parent: &str) -> Client {
        self.scoped_client(namespace, Some((namespace.into(), parent.into())))
    }

    fn scoped_client(&self, namespace: &str, scope: Option<(String, String)>) -> Client {
        let server = self.clone();
        Client::new(
            tower::service_fn(move |request: Request<Body>| {
                let server = server.clone();
                let scope = scope.clone();
                async move {
                    if let Some((namespace, parent)) = scope {
                        let prefix = format!(
                            "/apis/operator.kuberic.io/v1alpha2/namespaces/{namespace}/kubericsets"
                        );
                        let named = request.uri().path() == format!("{prefix}/{parent}");
                        let filtered = request.uri().path() == prefix
                            && form_urlencoded::parse(
                                request.uri().query().unwrap_or("").as_bytes(),
                            )
                            .any(|(key, value)| {
                                key == "fieldSelector" && value == format!("metadata.name={parent}")
                            });
                        if request.method() != Method::GET || !(named || filtered) {
                            let message = format!(
                                "Node client exceeded exact-parent read scope: {} {}",
                                request.method(),
                                request.uri()
                            );
                            server.store.lock().unwrap().unsupported(message.clone());
                            return Ok::<_, Infallible>(response(
                                403,
                                json!({
                                    "apiVersion": "v1", "kind": "Status", "status": "Failure",
                                    "code": 403, "reason": "Forbidden", "message": message,
                                }),
                            ));
                        }
                    }
                    Ok::<_, Infallible>(server.handle(request).await)
                }
            }),
            namespace,
        )
    }

    pub fn conflict_next(&self, kind: Kind, status: bool) {
        self.store.lock().unwrap().conflict = Some((kind, status));
    }

    pub fn lose_next_response(&self, kind: Kind, status: bool) {
        self.store.lock().unwrap().lose_response = Some((kind, status));
    }

    pub fn fail_next_response(&self, kind: Kind, status: bool) {
        self.store.lock().unwrap().fail_response = Some((kind, status));
    }

    pub fn conflict_next_delete(&self, kind: Kind) {
        self.store.lock().unwrap().delete_conflict = Some(kind);
    }

    pub fn lose_next_delete_response(&self, kind: Kind) {
        self.store.lock().unwrap().lose_delete_response = Some(kind);
    }

    pub fn deletes(&self) -> Vec<(Kind, String, String, Option<i64>)> {
        self.store.lock().unwrap().deletes.clone()
    }

    pub fn lose_object(&self, namespace: &str, kind: Kind, name: &str, uid: &str) {
        let mut store = self.store.lock().unwrap();
        let key = (namespace.to_owned(), kind, name.to_owned());
        let object = store.objects.get(&key).expect("lost object exists");
        assert_eq!(
            object["metadata"]["uid"], uid,
            "cannot lose another incarnation"
        );
        store.revision();
        store.remove(&key);
    }

    pub fn finalize(&self, namespace: &str, kind: Kind, name: &str, uid: &str) {
        let mut store = self.store.lock().unwrap();
        let key = (namespace.to_owned(), kind, name.to_owned());
        let object = store.objects.get(&key).expect("deleting object exists");
        assert_eq!(
            object["metadata"]["uid"], uid,
            "cannot finalize another incarnation"
        );
        assert!(
            !object["metadata"]["deletionTimestamp"].is_null(),
            "deletion was not requested"
        );
        assert!(
            object["metadata"]["finalizers"]
                .as_array()
                .is_none_or(Vec::is_empty),
            "foreign finalizer remains"
        );
        store.revision();
        store.remove(&key);
    }

    pub fn check(&self) {
        let error = self.store.lock().unwrap().unsupported.clone();
        assert!(error.is_none(), "unsupported mock API operation: {error:?}");
    }

    async fn handle(&self, request: Request<Body>) -> Response<Body> {
        let (parts, body) = request.into_parts();
        let body = body.collect_bytes().await.expect("test request body");
        if parts.method == Method::GET
            && form_urlencoded::parse(parts.uri.query().unwrap_or("").as_bytes())
                .any(|(name, value)| name == "watch" && value == "true")
        {
            return self.watch(&parts).await;
        }
        let paused = {
            let mut store = self.store.lock().unwrap();
            let matches = store.paused_write.is_some()
                && matches!(parts.method, Method::PUT | Method::DELETE)
                && route(&mut store, parts.uri.path()).is_ok_and(|route| {
                    !route.status
                        && route.name.as_ref().is_some_and(|name| {
                            store.paused_write.as_ref().is_some_and(|paused| {
                                paused.key == (route.namespace.clone(), route.kind, name.clone())
                            })
                        })
                });
            if matches {
                store.paused_write.take()
            } else {
                None
            }
        };
        if let Some(paused) = paused {
            paused
                .arrived
                .send(())
                .expect("paused-write observer dropped");
            paused
                .resume
                .await
                .expect("paused-write owner dropped without resuming");
        }
        let result = execute(&mut self.store.lock().unwrap(), &parts, &body);
        match result {
            Ok((code, body)) => response(code, body),
            Err(error) => response(
                error.0,
                json!({
                    "apiVersion": "v1", "kind": "Status", "status": "Failure",
                    "code": error.0, "reason": error.1, "message": error.2
                }),
            ),
        }
    }

    async fn watch(&self, parts: &http::request::Parts) -> Response<Body> {
        let setup = {
            let mut store = self.store.lock().unwrap();
            watch_route(&mut store, parts)
        };
        let (key, mut revision) = match setup {
            Ok(scope) => scope,
            Err(error) => {
                return response(
                    error.0,
                    json!({
                        "apiVersion": "v1", "kind": "Status", "status": "Failure",
                        "code": error.0, "reason": error.1, "message": error.2,
                    }),
                )
            }
        };
        let changed = self.store.lock().unwrap().changed.clone();
        loop {
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let frame = {
                let mut store = self.store.lock().unwrap();
                if let Some(code) = store.read_failure.or_else(|| store.watch_error.take()) {
                    store.failed_reads += 1;
                    Some(json!({"type": "ERROR", "object": {
                        "apiVersion": "v1", "kind": "Status", "status": "Failure",
                        "code": code,
                        "reason": if code == 410 { "Expired" } else if code == 403 { "Forbidden" } else { "ServiceUnavailable" },
                        "message": "injected watch failure",
                    }}))
                } else {
                    // This fixture returns one complete event per response.
                    store
                        .events
                        .iter()
                        .find(|(version, scope, _)| scope == &key && *version > revision)
                        .map(|(version, _, event)| {
                            revision = *version;
                            event.clone()
                        })
                }
            };
            if let Some(frame) = frame {
                let mut bytes = serde_json::to_vec(&frame).unwrap();
                bytes.push(b'\n');
                return Response::builder()
                    .header("content-type", "application/json")
                    .body(Body::from(bytes))
                    .unwrap();
            }
            notified.await;
        }
    }
}

struct Failure(u16, &'static str, String);
fn conflict(message: &str) -> Failure {
    Failure(409, "Conflict", message.into())
}
fn bad(message: &str) -> Failure {
    Failure(400, "BadRequest", message.into())
}
fn response(code: u16, value: Value) -> Response<Body> {
    Response::builder()
        .status(code)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&value).unwrap()))
        .unwrap()
}

struct Route {
    namespace: String,
    kind: Kind,
    name: Option<String>,
    status: bool,
}

fn watch_route(store: &mut Store, parts: &http::request::Parts) -> Result<(Key, u64), Failure> {
    let route = route(store, parts.uri.path())?;
    if parts.method == Method::GET {
        if let Some(code) = store.read_failure {
            store.failed_reads += 1;
            return Err(Failure(
                code,
                if code == 403 {
                    "Forbidden"
                } else {
                    "ServiceUnavailable"
                },
                "injected persistent read failure".into(),
            ));
        }
    }
    if route.kind != Kind::Set || route.name.is_some() {
        return Err(store.unsupported("watch outside KubericSet collection"));
    }
    let mut name = None;
    let mut revision = 0;
    for (key, value) in form_urlencoded::parse(parts.uri.query().unwrap_or("").as_bytes()) {
        match key.as_ref() {
            "fieldSelector" => {
                name = Some(
                    value
                        .strip_prefix("metadata.name=")
                        .filter(|name| !name.is_empty() && !name.contains(','))
                        .ok_or_else(|| bad("watch requires one exact name field selector"))?
                        .to_owned(),
                );
            }
            "resourceVersion" => {
                revision = value
                    .parse()
                    .map_err(|_| bad("invalid mock watch revision"))?
            }
            "watch" if value == "true" => {}
            "allowWatchBookmarks" | "timeoutSeconds" => {}
            _ => return Err(store.unsupported(format!("watch query {key}"))),
        }
    }
    let name = name.ok_or_else(|| bad("watch requires a name field selector"))?;
    store.watch_requests.push(format!("metadata.name={name}"));
    Ok(((route.namespace, Kind::Set, name), revision))
}

fn route(store: &mut Store, path: &str) -> Result<Route, Failure> {
    let segments = path.split('/').collect::<Vec<_>>();
    let (namespace, resource, rest, custom) = match segments.as_slice() {
        ["", "api", "v1", "namespaces", namespace, resource, rest @ ..] => {
            (*namespace, *resource, rest, false)
        }
        ["", "apis", "operator.kuberic.io", "v1alpha2", "namespaces", namespace, resource, rest @ ..] => {
            (*namespace, *resource, rest, true)
        }
        ["", "apis", "discovery.k8s.io", "v1", "namespaces", namespace, "endpointslices", rest @ ..] => {
            (*namespace, "endpointslices", rest, false)
        }
        ["", "apis", "rbac.authorization.k8s.io", "v1", "namespaces", namespace, resource, rest @ ..] => {
            (*namespace, *resource, rest, false)
        }
        _ => return Err(store.unsupported(format!("route {path}"))),
    };
    let kind = match (custom, resource) {
        (true, "kubericsets") => Kind::Set,
        (false, "pods") => Kind::Pod,
        (false, "configmaps") => Kind::ConfigMap,
        (false, "services") => Kind::Service,
        (false, "endpointslices") => Kind::EndpointSlice,
        (false, "serviceaccounts") => Kind::ServiceAccount,
        (false, "roles") => Kind::Role,
        (false, "rolebindings") => Kind::RoleBinding,
        _ => return Err(store.unsupported(format!("resource {resource}"))),
    };
    let (name, status) = match rest {
        [] => (None, false),
        [name] => (Some((*name).to_owned()), false),
        [name, "status"] if matches!(kind, Kind::Set | Kind::Pod) => {
            (Some((*name).to_owned()), true)
        }
        _ => return Err(store.unsupported(format!("subresource {path}"))),
    };
    Ok(Route {
        namespace: namespace.into(),
        kind,
        name,
        status,
    })
}

fn validate_object(object: &Value, route: &Route, name: &str) -> Result<(), Failure> {
    if object["apiVersion"] != route.kind.version()
        || object["kind"] != route.kind.kind()
        || object["metadata"]["name"] != name
        || object["metadata"]
            .get("namespace")
            .is_some_and(|namespace| !namespace.is_null() && namespace != &route.namespace)
    {
        return Err(bad(
            "object identity does not match the namespaced API route",
        ));
    }
    Ok(())
}

fn execute(
    store: &mut Store,
    parts: &http::request::Parts,
    bytes: &[u8],
) -> Result<(u16, Value), Failure> {
    let route = route(store, parts.uri.path())?;
    if parts.method == Method::GET {
        if let Some(code) = store.read_failure {
            store.failed_reads += 1;
            return Err(Failure(
                code,
                if code == 403 {
                    "Forbidden"
                } else {
                    "ServiceUnavailable"
                },
                "injected persistent read failure".into(),
            ));
        }
    }
    if parts.method == Method::GET && store.fail_read == Some(route.kind) {
        store.fail_read = None;
        return Err(Failure(
            503,
            "ServiceUnavailable",
            "injected read failure".into(),
        ));
    }
    let mut labels = Vec::new();
    let mut selected_name = None;
    for (name, value) in form_urlencoded::parse(parts.uri.query().unwrap_or("").as_bytes()) {
        if parts.method != Method::GET || route.name.is_some() {
            return Err(store.unsupported(format!("query {name}")));
        }
        if name == "fieldSelector" {
            selected_name = Some(
                value
                    .strip_prefix("metadata.name=")
                    .filter(|name| !name.is_empty() && !name.contains(','))
                    .ok_or_else(|| bad("list requires one exact name field selector"))?
                    .to_owned(),
            );
            continue;
        }
        if matches!(name.as_ref(), "limit" | "resourceVersion") {
            continue;
        }
        if name != "labelSelector" {
            return Err(store.unsupported(format!("query {name}")));
        }
        for pair in value.split(',').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| store.unsupported("non-equality selector"))?;
            labels.push((key.to_owned(), value.to_owned()));
        }
    }
    if parts.method == Method::GET && route.name.is_none() {
        let items: Vec<_> = store
            .objects
            .iter()
            .filter(|((namespace, kind, name), object)| {
                namespace == &route.namespace
                    && kind == &route.kind
                    && selected_name
                        .as_ref()
                        .is_none_or(|selected| selected == name)
                    && labels.iter().all(|(key, value)| {
                        object["metadata"]["labels"][key].as_str() == Some(value)
                    })
            })
            .map(|(_, object)| object.clone())
            .collect();
        return Ok((
            200,
            json!({"apiVersion": route.kind.version(), "kind": format!("{}List", route.kind.kind()), "metadata": {"resourceVersion": store.revision.to_string()}, "items": items}),
        ));
    }
    if parts.method == Method::POST && route.name.is_none() {
        let mut object: Value = serde_json::from_slice(bytes).map_err(|_| bad("invalid JSON"))?;
        let name = object["metadata"]["name"]
            .as_str()
            .ok_or_else(|| bad("missing name"))?
            .to_owned();
        validate_object(&object, &route, &name)?;
        let key = (route.namespace.clone(), route.kind, name);
        if store.objects.contains_key(&key) {
            return Err(Failure(409, "AlreadyExists", "object exists".into()));
        }
        if !object["metadata"]["uid"].is_null() || !object["metadata"]["resourceVersion"].is_null()
        {
            return Err(bad("create supplied server-owned identity"));
        }
        object["apiVersion"] = json!(route.kind.version());
        object["kind"] = json!(route.kind.kind());
        object["metadata"]["namespace"] = json!(route.namespace);
        object["metadata"]["uid"] = json!(uuid::Uuid::new_v4().to_string());
        object["metadata"]["resourceVersion"] = store.revision();
        if route.kind == Kind::Set {
            object["metadata"]["generation"] = json!(1);
        }
        if route.kind == Kind::Service {
            let assigned = format!(
                "10.96.{}.{}",
                store.revision / 250 % 250,
                store.revision % 250 + 1
            );
            let ip = if object["metadata"]["name"]
                .as_str()
                .is_some_and(|name| name.ends_with("-fm"))
            {
                store.fm_service_ip.clone().unwrap_or(assigned)
            } else {
                assigned
            };
            object["spec"]["clusterIP"] = json!(ip);
            object["spec"]["clusterIPs"] = json!([ip]);
        }
        if route.kind == Kind::Pod {
            for container in object["spec"]["containers"]
                .as_array_mut()
                .into_iter()
                .flatten()
            {
                for variable in container["env"].as_array_mut().into_iter().flatten() {
                    if let Some(field) = variable
                        .pointer_mut("/valueFrom/fieldRef")
                        .and_then(Value::as_object_mut)
                    {
                        field.entry("apiVersion").or_insert_with(|| json!("v1"));
                    }
                }
            }
        }
        object
            .as_object_mut()
            .ok_or_else(|| bad("object is not a map"))?
            .remove("status");
        store.insert(key, object.clone());
        return Ok((201, object));
    }
    let name = route
        .name
        .as_ref()
        .ok_or_else(|| store.unsupported(format!("method {}", parts.method)))?;
    let key = (route.namespace.clone(), route.kind, name.clone());
    let old = store
        .objects
        .get(&key)
        .cloned()
        .ok_or_else(|| Failure(404, "NotFound", "object absent".into()))?;
    if parts.method == Method::GET && !route.status {
        return Ok((200, old));
    }
    if parts.method == Method::DELETE && !route.status {
        let options: Value =
            serde_json::from_slice(bytes).map_err(|_| bad("invalid DeleteOptions"))?;
        if options["preconditions"]["uid"] != old["metadata"]["uid"] {
            return Err(conflict("delete requires the exact UID"));
        }
        if let Some(version) = options["preconditions"].get("resourceVersion") {
            if version != &old["metadata"]["resourceVersion"] {
                return Err(conflict("delete resourceVersion changed"));
            }
        }
        if store.delete_conflict == Some(route.kind) {
            store.delete_conflict = None;
            let mut bumped = old;
            bumped["metadata"]["resourceVersion"] = store.revision();
            store.insert(key, bumped);
            return Err(conflict("injected concurrent deletion update"));
        }
        if !old["metadata"]["deletionTimestamp"].is_null() {
            return Ok((200, old));
        }
        let grace = options["gracePeriodSeconds"].as_i64();
        let finalizers = old["metadata"]["finalizers"]
            .as_array()
            .is_some_and(|finalizers| !finalizers.is_empty());
        let held = finalizers || (route.kind == Kind::Pod && grace != Some(0));
        let mut deleted = old.clone();
        deleted["metadata"]["deletionTimestamp"] =
            serde_json::to_value(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::now(),
            ))
            .unwrap();
        if route.kind == Kind::Pod {
            deleted["metadata"]["deletionGracePeriodSeconds"] = json!(grace.unwrap_or(30));
        }
        if route.kind == Kind::Set {
            deleted["metadata"]["generation"] =
                json!(old["metadata"]["generation"].as_i64().unwrap() + 1);
        }
        deleted["metadata"]["resourceVersion"] = store.revision();
        store.deletes.push((
            route.kind,
            name.clone(),
            old["metadata"]["uid"].as_str().unwrap().into(),
            grace,
        ));
        if held {
            store.insert(key, deleted.clone());
        } else {
            store.remove(&key);
        }
        if store.lose_delete_response == Some(route.kind) {
            store.lose_delete_response = None;
            return Err(Failure(
                500,
                "InternalError",
                "injected lost deletion response after commit".into(),
            ));
        }
        return Ok((200, deleted));
    }
    if parts.method != Method::PUT {
        return Err(store.unsupported(format!("method {} {}", parts.method, parts.uri)));
    }
    let incoming: Value = serde_json::from_slice(bytes).map_err(|_| bad("invalid JSON"))?;
    validate_object(&incoming, &route, name)?;
    if incoming["metadata"]["uid"] != old["metadata"]["uid"]
        || incoming["metadata"]["resourceVersion"] != old["metadata"]["resourceVersion"]
    {
        return Err(conflict("UID/resourceVersion changed"));
    }
    if !route.status && !old["metadata"]["deletionTimestamp"].is_null() {
        if incoming["metadata"]["deletionTimestamp"] != old["metadata"]["deletionTimestamp"] {
            return Err(bad("deletionTimestamp is immutable"));
        }
        if incoming["metadata"]["finalizers"]
            .as_array()
            .is_some_and(|finalizers| {
                finalizers.iter().any(|finalizer| {
                    !old["metadata"]["finalizers"]
                        .as_array()
                        .is_some_and(|old| old.contains(finalizer))
                })
            })
        {
            return Err(bad("new finalizers cannot be added during deletion"));
        }
    }
    if store.conflict == Some((route.kind, route.status)) {
        store.conflict = None;
        let mut bumped = old;
        bumped["metadata"]["resourceVersion"] = store.revision();
        store.insert(key, bumped);
        return Err(conflict("injected concurrent update"));
    }
    if store.fail_response == Some((route.kind, route.status)) {
        store.fail_response = None;
        return Err(Failure(
            500,
            "InternalError",
            "injected failure without committing the write".into(),
        ));
    }
    if route.kind == Kind::ConfigMap
        && old["immutable"] == true
        && (incoming["data"] != old["data"]
            || incoming["binaryData"] != old["binaryData"]
            || incoming["immutable"] != true)
    {
        return Err(Failure(
            422,
            "Invalid",
            "immutable ConfigMap data changed".into(),
        ));
    }
    let mut next = if route.status {
        let mut next = old.clone();
        next["status"] = incoming["status"].clone();
        next
    } else {
        let mut next = incoming;
        if let Some(status) = old.get("status") {
            next["status"] = status.clone();
        }
        if route.kind == Kind::Set {
            next["metadata"]["generation"] = if next["spec"] != old["spec"] {
                json!(old["metadata"]["generation"].as_i64().unwrap() + 1)
            } else {
                old["metadata"]["generation"].clone()
            };
        }
        next
    };
    next["metadata"]["resourceVersion"] = store.revision();
    if !route.status
        && route.kind != Kind::Pod
        && !next["metadata"]["deletionTimestamp"].is_null()
        && next["metadata"]["finalizers"]
            .as_array()
            .is_none_or(Vec::is_empty)
    {
        store.remove(&key);
    } else {
        store.insert(key, next.clone());
    }
    if store.lose_response == Some((route.kind, route.status)) {
        store.lose_response = None;
        return Err(Failure(
            500,
            "InternalError",
            "injected lost response after commit".into(),
        ));
    }
    Ok((200, next))
}
