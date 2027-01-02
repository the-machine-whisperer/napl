use serde_json::{json, Map, Value};

const HASH: &str = "^[0-9a-f]{64}$";

fn schema(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn json_body(name: &str) -> Value {
    json!({"application/json": {"schema": schema(name)}})
}

fn request(name: &str) -> Value {
    json!({"required": true, "content": json_body(name)})
}

fn bytes() -> Value {
    json!({"application/octet-stream": {"schema": {"type": "string", "format": "binary"}}})
}

fn answers(success: &[(&str, &str, Option<Value>)], refusals: &[&str]) -> Value {
    let mut out = Map::new();
    for (status, description, content) in success {
        let mut answer = json!({ "description": description });
        if let Some(content) = content {
            answer["content"] = content.clone();
        }
        out.insert((*status).to_string(), answer);
    }
    for status in refusals {
        out.insert(
            (*status).to_string(),
            json!({"$ref": "#/components/responses/Error"}),
        );
    }
    Value::Object(out)
}

fn open_operation(id: &str, responses: Value) -> Value {
    json!({"operationId": id, "security": [], "responses": responses})
}

fn operation(id: &str, responses: Value) -> Value {
    json!({"operationId": id, "responses": responses})
}

fn with(mut operation: Value, key: &str, value: Value) -> Value {
    operation[key] = value;
    operation
}

fn path_parameter(name: &str) -> Value {
    json!({"name": name, "in": "path", "required": true, "schema": {"type": "string"}})
}

fn query_parameter(name: &str, required: bool, schema: Value) -> Value {
    json!({"name": name, "in": "query", "required": required, "schema": schema})
}

fn exact(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": properties,
    })
}

fn nullable_hash() -> Value {
    json!({"type": ["string", "null"], "pattern": HASH})
}

fn records() -> Value {
    json!({
        "type": "object",
        "description": "the record files of the branch's store, by path under .napl/store: provenance/<transition>, proposals/<id>, verdicts/<key>, questions/<id> and policy, each listing object names (absent only in policy)",
        "additionalProperties": {"type": "array", "items": {"type": "string", "pattern": "^([0-9a-f]{64}|absent)$"}},
    })
}

fn hashes() -> Value {
    json!({"type": "array", "items": schema("Hash")})
}

fn auth_paths() -> Value {
    json!({
        "/v1/auth/device": {"post": with(
            open_operation("deviceStart", answers(&[("200", "a device code and the user code to show", Some(json_body("DeviceCode")))], &["400", "408", "413", "429", "503"])),
            "requestBody", request("DeviceRequest"),
        )},
        "/v1/auth/token": {"post": with(
            open_operation("deviceToken", answers(&[("200", "the tokens of an approved code", Some(json_body("Tokens")))], &["400", "408", "413", "503"])),
            "requestBody", request("DeviceTokenRequest"),
        )},
        "/v1/auth/refresh": {"post": with(
            open_operation("refresh", answers(&[("200", "a new pair; the presented refresh token is dead", Some(json_body("Tokens")))], &["400", "401", "408", "413", "503"])),
            "requestBody", request("RefreshRequest"),
        )},
        "/v1/auth/revoke": {"post": operation("revoke", answers(&[("204", "the sign-in chain, or the project token and every token made with it, is revoked", None)], &["401", "503"]))},
        "/v1/auth/device/approve": {"post": with(
            operation("deviceApprove", answers(&[("204", "the code signs the caller in", None)], &["400", "401", "408", "413", "429", "503"])),
            "requestBody", request("ApproveRequest"),
        )},
        "/v1/auth/me": {"get": operation("me", answers(&[("200", "the principal and its projects; a project grant is answered as its actor, token:<8 hex>, with its one project", Some(json_body("Me")))], &["401", "503"]))},
        "/v1/auth/web-links": {"post": with(
            operation("webLink", answers(&[("200", "a single-use sign-in link for the web read surface", Some(json_body("WebLink")))], &["400", "401", "404", "408", "413", "429", "503"])),
            "requestBody", request("WebLinkRequest"),
        )},
    })
}

fn object_paths() -> Value {
    json!({
        "/v1/p/{project}/objects:missing": {
            "parameters": [path_parameter("project")],
            "post": with(
                operation("objectsMissing", answers(&[("200", "the names not stored", Some(json_body("ObjectsMissingResponse")))], &["400", "401", "403", "404", "408", "413", "503"])),
                "requestBody", request("ObjectsMissingRequest"),
            ),
        },
        "/v1/p/{project}/objects": {
            "parameters": [path_parameter("project")],
            "post": with(
                with(
                    operation("objectBatch", answers(&[("200", "what a PUT of each object would have said, in the order sent", Some(json_body("ObjectBatchResponse")))], &["400", "401", "403", "404", "408", "413", "503"])),
                    "requestBody", json!({"required": true, "content": bytes()}),
                ),
                "description", json!("Several objects in one body, at most 256 and 16842752 bytes in all, as `GET refs` says in `batch`. The body is one or more parts, each `name SP length [SP \"relayed\"] LF` followed by exactly `length` bytes: `name` is 64 lowercase hex, `length` is `0` or up to 8 digits without a leading zero, and `relayed` is `?relayed=true` of a PUT. Each object is judged, stored and counted as its PUT would be, one after the other, and one refused object stops no other. A body that does not have this form (`usage`), that is too long or holds too many objects (`resource-limit`), or a query string (`usage`) refuses the whole batch: nothing is judged and no row is written."),
            ),
        },
        "/v1/p/{project}/objects/{sha256}": {
            "parameters": [path_parameter("project"), path_parameter("sha256")],
            "put": with(
                with(
                    with(
                        operation("objectPut", answers(&[
                            ("200", "already stored", Some(json_body("ObjectPutResponse"))),
                            ("201", "stored", Some(json_body("ObjectPutResponse"))),
                        ], &["400", "401", "403", "404", "408", "413", "422", "503"])),
                        "requestBody", json!({"required": true, "content": bytes()}),
                    ),
                    "description", json!("What may never be sent is refused with 422, not stored and counted in one `ingress.refused` audit row whose `after` is the length of the body: `kind-not-syncable`, `member-not-syncable` (a member the kind does not name, or no JSON object where the kind holds no free text), `code-not-syncable` (a tree names the blob as code and nothing else names it), `draft-not-syncable` and `secret-detected`. The `kind` of the answer is `unknown` for a kind the store does not know."),
                ),
                "parameters", json!([{
                    "name": "relayed",
                    "in": "query",
                    "required": false,
                    "description": "true for a decision the caller carries for someone else: it is stored and never counts as the caller's approval",
                    "schema": {"type": "boolean", "default": false},
                }]),
            ),
            "get": operation("objectGet", answers(&[("200", "the envelope bytes", Some(bytes()))], &["400", "401", "403", "404", "503"])),
        },
    })
}

fn ref_paths() -> Value {
    json!({
        "/v1/p/{project}/refs": {
            "parameters": [path_parameter("project")],
            "get": operation("refList", answers(&[("200", "every set ref", Some(json_body("RefList")))], &["401", "403", "404", "503"])),
        },
        "/v1/p/{project}/refs/{ref}": {
            "parameters": [path_parameter("project"), path_parameter("ref")],
            "get": operation("refGet", answers(&[("200", "the ref, value null when unset", Some(json_body("RefEntry")))], &["400", "401", "403", "404", "503"])),
        },
        "/v1/p/{project}/refs/{ref}:cas": {
            "parameters": [path_parameter("project"), path_parameter("ref")],
            "post": with(
                with(
                    operation("refCas", answers(&[("200", "moved", Some(json_body("CasResponse")))], &["400", "401", "403", "404", "408", "409", "413", "422", "503"])),
                    "requestBody", request("CasRequest"),
                ),
                "description", json!("A refused move of a never-sent class leaves one `ingress.refused` audit row: an unknown field, a ref name outside the allowed ones, a secret in the ref name, the reason or a record path, a draft proposal, a promised object that is stored, and `code-not-syncable`, a stored blob the closure reaches as code only. That blob is removed, and `after` is its stored size; for the others it is the length of the body."),
            ),
        },
        "/v1/p/{project}/events": {
            "parameters": [path_parameter("project")],
            "get": with(
                operation("events", answers(&[("200", "one page of ref moves", Some(json_body("EventPage")))], &["400", "401", "403", "404", "503"])),
                "parameters", json!([
                    query_parameter("after", false, json!({"type": "integer", "minimum": 0, "default": 0})),
                    query_parameter("wait", false, json!({"type": "integer", "minimum": 0, "maximum": 30, "default": 25})),
                    query_parameter("limit", false, json!({"type": "integer", "minimum": 1, "maximum": 1000, "default": 1000})),
                ]),
            ),
        },
        "/v1/p/{project}/q": {
            "parameters": [path_parameter("project")],
            "get": with(
                operation("query", answers(&[("200", "what `napl q <expr>` prints for the branch, promised files marked", Some(json!({"application/json": {"schema": {}}})))], &["400", "401", "403", "404", "413", "500", "503"])),
                "parameters", json!([
                    query_parameter("ref", false, json!({"type": "string", "default": "branches/main"})),
                    query_parameter("expr", true, json!({"type": "string", "minLength": 1})),
                ]),
            ),
        },
    })
}

fn tenancy_paths() -> Value {
    json!({
        "/v1/p/{project}/tokens": {
            "parameters": [path_parameter("project")],
            "post": with(
                operation("tokenMint", answers(&[("200", "the grant, shown once", Some(json_body("Grant")))], &["400", "401", "403", "404", "408", "413", "503"])),
                "requestBody", request("GrantRequest"),
            ),
        },
        "/v1/p/{project}/invitations": {
            "parameters": [path_parameter("project")],
            "post": with(
                with(
                    operation("invite", answers(&[("200", "a single-use sign-in and membership link, shown once", Some(json_body("Invitation")))], &["400", "401", "403", "404", "408", "413", "429", "503"])),
                    "requestBody", request("InvitationRequest"),
                ),
                "description", json!("The caller is a signed-in owner; a project grant is `forbidden`. A principal holds one open link per project: inviting again ends the earlier one. A principal who is a member already keeps their role. The link alone signs in only a name with no place in the caller's org, and a sign-in made through it reaches the projects of that org only."),
            ),
        },
        "/v1/p/{project}/members": {
            "parameters": [path_parameter("project")],
            "get": operation("memberList", answers(&[("200", "the members", Some(json_body("MemberList")))], &["401", "403", "404", "503"])),
        },
        "/v1/p/{project}/members/{principal}": {
            "parameters": [path_parameter("project"), path_parameter("principal")],
            "put": with(
                operation("memberPut", answers(&[("200", "the member with its role", Some(json_body("MemberEntry")))], &["400", "401", "403", "404", "408", "409", "413", "503"])),
                "requestBody", request("MemberRequest"),
            ),
            "delete": operation("memberRemove", answers(&[("204", "removed, with every grant it minted", None)], &["401", "403", "404", "409", "503"])),
        },
        "/v1/p/{project}/policy": {
            "parameters": [path_parameter("project")],
            "get": operation("policyGet", answers(&[("200", "the hosted policy", Some(json_body("HostedPolicy")))], &["401", "403", "404", "503"])),
            "put": with(
                with(
                    operation("policySet", answers(&[("200", "the policy as stored", Some(json_body("HostedPolicy")))], &["400", "401", "403", "404", "408", "413", "422", "503"])),
                    "requestBody", request("PolicyRequest"),
                ),
                "description", json!("An owner's policy that names an unknown field, asks for rawSync or holds a secret is refused and leaves one `ingress.refused` audit row whose `after` is the length of the body."),
            ),
        },
    })
}

fn wire_schemas() -> Value {
    json!({
        "Hash": {"type": "string", "pattern": HASH},
        "ObjectsMissingRequest": exact(json!({"v": {"const": 1}, "names": {"type": "array", "minItems": 1, "maxItems": 10000, "items": schema("Hash")}}), &["names"]),
        "ObjectsMissingResponse": exact(json!({"v": {"const": 1}, "missing": hashes()}), &["v", "missing"]),
        "ObjectPutResponse": exact(json!({"v": {"const": 1}, "name": schema("Hash"), "kind": {"type": "string"}, "stored": {"enum": ["created", "exists"]}}), &["v", "name", "kind", "stored"]),
        "RefEntry": exact(json!({"v": {"const": 1}, "ref": {"type": "string"}, "value": nullable_hash(), "version": {"type": "integer", "minimum": 0}, "records": records()}), &["ref", "value", "version"]),
        "ObjectBatchResponse": exact(json!({"v": {"const": 1}, "results": {"type": "array", "items": exact(json!({
            "name": schema("Hash"),
            "status": {"type": "integer", "description": "the status a PUT of the object would have answered"},
            "body": {"oneOf": [schema("ObjectPutResponse"), schema("SyncError")]},
        }), &["name", "status", "body"])}}), &["v", "results"]),
        "RefList": exact(json!({"v": {"const": 1}, "refs": {"type": "array", "items": schema("RefEntry")}, "version": {"type": "integer", "minimum": 0}, "batch": exact(json!({
            "maxObjects": {"type": "integer", "description": "the most objects one batch holds"},
            "maxBytes": {"type": "integer", "description": "the most bytes the body of a batch has"},
        }), &["maxObjects", "maxBytes"])}), &["v", "refs", "version"]),
        "CasRequest": exact(json!({
            "v": {"const": 1},
            "expected": nullable_hash(),
            "next": nullable_hash(),
            "closure": hashes(),
            "promised": hashes(),
            "decisions": hashes(),
            "reason": {"type": "string", "maxLength": 200},
            "reset": {"type": "boolean"},
            "records": records(),
        }), &["expected", "next", "closure"]),
        "CasResponse": exact(json!({"v": {"const": 1}, "ref": {"type": "string"}, "value": nullable_hash(), "version": {"type": "integer", "minimum": 1}}), &["v", "ref", "value", "version"]),
        "Event": exact(json!({
            "version": {"type": "integer", "minimum": 1},
            "ref": {"type": "string"},
            "before": nullable_hash(),
            "after": nullable_hash(),
            "reset": {"type": "boolean"},
            "at": {"type": "string", "format": "date-time"},
            "requestId": {"type": "string", "maxLength": 128},
        }), &["version", "ref", "before", "after", "reset"]),
        "EventPage": exact(json!({"v": {"const": 1}, "events": {"type": "array", "items": schema("Event")}, "last": {"type": "integer", "minimum": 0}, "more": {"type": "boolean"}}), &["v", "events", "last", "more"]),
    })
}

fn error_schemas() -> Value {
    json!({
        "UnsatisfiedPolicy": {
            "type": "object",
            "required": ["mode", "minApprovals", "approvers", "satisfiedBy", "unapproved"],
            "properties": {
                "mode": {"type": "string"},
                "minApprovals": {"type": "integer"},
                "approvers": {"type": "array", "items": {"type": "string"}},
                "satisfiedBy": {"type": "array", "items": {"type": "string"}},
                "unapproved": {"type": "array", "items": {
                    "type": "object",
                    "required": ["snapshot", "module", "reason", "proposals"],
                    "properties": {
                        "snapshot": schema("Hash"),
                        "module": {"type": ["string", "null"]},
                        "reason": {"enum": ["no-proposal", "not-the-approved-change", "approvals-missing", "module-removed", "merge-differs", "history-unreadable"]},
                        "proposals": hashes(),
                    },
                }},
            },
        },
        "SyncError": {
            "type": "object",
            "required": ["v", "contractVersion", "status", "outcome", "detail"],
            "properties": {
                "v": {"const": 1},
                "contractVersion": {"type": "integer", "minimum": 0},
                "status": {"type": "integer"},
                "outcome": {"type": "string"},
                "detail": {"type": "string"},
                "current": nullable_hash(),
                "version": {"type": "integer"},
                "reason": {"enum": ["stale-expected", "non-fast-forward"]},
                "missing": hashes(),
                "names": hashes(),
                "kind": {"type": "string"},
                "rules": {"type": "array", "items": {"type": "string"}},
                "field": {"type": "string"},
                "exitCode": {"type": "integer"},
                "policy": schema("UnsatisfiedPolicy"),
                "retryAfterSeconds": {"type": "integer"},
                "message": {"type": "string", "description": "for frozen, suspended and quota-exceeded: what a person should be told"},
            },
        },
    })
}

fn account_schemas() -> Value {
    let role = json!({"enum": ["owner", "contributor", "reviewer", "ci"]});
    let policy = json!({"type": "object", "description": "the I-10 policy document. The hosted service refuses rawSync and review.viaPr set to true with policy-invalid, a pull request review does not count as an approval yet and review.approvers names who must approve; a stored true reads as false"});
    let protected = json!({"type": "array", "maxItems": 32, "items": {"type": "string", "pattern": "^branches/"}});
    let days = json!({"type": ["integer", "null"], "minimum": 1, "maximum": 3650});
    json!({
        "Status": exact(json!({"status": {"const": "ok"}}), &["status"]),
        "Role": role,
        "DeviceRequest": exact(json!({"v": {"const": 1}, "client": {"const": "napl-sync"}}), &["client"]),
        "DeviceCode": exact(json!({
            "deviceCode": {"type": "string"},
            "userCode": {"type": "string", "pattern": "^[BCDFGHJKLMNPQRSTVWXZ]{4}-[BCDFGHJKLMNPQRSTVWXZ]{4}$"},
            "verificationUri": {"type": "string", "format": "uri", "description": "a page a person opens in a browser to approve the user code"},
            "interval": {"type": "integer"},
            "expiresIn": {"type": "integer"},
        }), &["deviceCode", "userCode", "verificationUri", "interval", "expiresIn"]),
        "DeviceTokenRequest": exact(json!({"v": {"const": 1}, "deviceCode": {"type": "string"}}), &["deviceCode"]),
        "RefreshRequest": exact(json!({"v": {"const": 1}, "refreshToken": {"type": "string"}}), &["refreshToken"]),
        "ApproveRequest": exact(json!({"v": {"const": 1}, "userCode": {"type": "string"}}), &["userCode"]),
        "Tokens": exact(json!({
            "accessToken": {"type": "string"},
            "refreshToken": {"type": "string"},
            "expiresIn": {"type": "integer"},
            "principal": {"type": "string"},
        }), &["accessToken", "refreshToken", "expiresIn", "principal"]),
        "WebLinkRequest": exact(json!({"v": {"const": 1}, "project": {"type": "string"}}), &[]),
        "WebLink": exact(json!({"v": {"const": 1}, "url": {"type": "string", "format": "uri"}, "expiresIn": {"type": "integer", "maximum": 300}}), &["v", "url", "expiresIn"]),
        "Me": exact(json!({
            "principal": {"type": "string"},
            "projects": {"type": "array", "items": exact(json!({"project": {"type": "string"}, "role": schema("Role")}), &["project", "role"])},
        }), &["principal", "projects"]),
        "GrantRequest": exact(json!({"v": {"const": 1}, "role": schema("Role"), "expiresIn": {"type": "integer", "minimum": 1, "maximum": 31622400}}), &["role"]),
        "InvitationRequest": exact(json!({"v": {"const": 1}, "principal": {"type": "string"}, "role": {"enum": ["owner", "contributor", "reviewer"]}}), &["principal", "role"]),
        "Invitation": exact(json!({"v": {"const": 1}, "url": {"type": "string", "format": "uri", "description": "a page a person opens in a browser"}, "expiresIn": {"const": 604800}}), &["v", "url", "expiresIn"]),
        "Grant": exact(json!({"v": {"const": 1}, "token": {"type": "string"}}), &["v", "token"]),
        "MemberRequest": exact(json!({"v": {"const": 1}, "role": schema("Role")}), &["role"]),
        "MemberEntry": exact(json!({"v": {"const": 1}, "principal": {"type": "string"}, "role": schema("Role")}), &["principal", "role"]),
        "MemberList": exact(json!({"v": {"const": 1}, "members": {"type": "array", "items": schema("MemberEntry")}}), &["v", "members"]),
        "PolicyRequest": exact(json!({"v": {"const": 1}, "policy": policy, "protectedRefs": protected, "retentionDays": days}), &["policy"]),
        "HostedPolicy": exact(json!({"v": {"const": 1}, "policy": policy, "protectedRefs": protected, "retentionDays": days}), &["v", "policy", "protectedRefs", "retentionDays"]),
    })
}

fn merged(parts: Vec<Value>) -> Value {
    let mut out = Map::new();
    for part in parts {
        if let Value::Object(entries) = part {
            out.extend(entries);
        }
    }
    Value::Object(out)
}

fn client_age_components() -> Value {
    json!({
        "parameters": {"NaplClient": {
            "name": "napl-client",
            "in": "header",
            "required": false,
            "description": "What napl-sync says of itself on every request, and nothing more: its version and, where the build was made as a release, the day of the release. The server reads the day to tell an old client, stores nothing of it and refuses nobody for it.",
            "schema": {"type": "string", "pattern": "^napl-sync/[0-9]+\\.[0-9]+\\.[0-9]+(; released=[0-9]{4}-[0-9]{2}-[0-9]{2})?$"},
        }},
        "headers": {
            "Deprecation": {
                "description": "RFC 9745. Sent on the answer to a request whose release date lies more than 180 days back: the day support for that release ended, 180 days after it, as @ and Unix seconds.",
                "schema": {"type": "string", "pattern": "^@[0-9]+$"},
            },
            "Link": {
                "description": "Sent with Deprecation: the page on client versions, with rel=\"deprecation\".",
                "schema": {"type": "string"},
            },
        },
    })
}

fn announced(mut answer: Value) -> Value {
    if answer.get("$ref").is_none() {
        answer["headers"] = json!({
            "Deprecation": {"$ref": "#/components/headers/Deprecation"},
            "Link": {"$ref": "#/components/headers/Link"},
        });
    }
    answer
}

fn with_client_age(mut paths: Value) -> Value {
    let client = json!({"$ref": "#/components/parameters/NaplClient"});
    let operations = paths
        .as_object_mut()
        .into_iter()
        .flat_map(Map::values_mut)
        .filter_map(Value::as_object_mut)
        .flat_map(Map::values_mut)
        .filter(|operation| operation.is_object());
    for operation in operations {
        let mut parameters = operation["parameters"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        parameters.push(client.clone());
        operation["parameters"] = Value::Array(parameters);
        if let Some(responses) = operation["responses"].as_object_mut() {
            for answer in responses.values_mut() {
                *answer = announced(answer.take());
            }
        }
    }
    paths
}

pub fn document() -> Value {
    let probes = json!({
        "/healthz": {"get": open_operation("health", answers(&[("200", "the process is up", Some(json_body("Status")))], &[]))},
        "/readyz": {"get": open_operation("ready", answers(&[("200", "the database and the bucket answer", Some(json_body("Status")))], &["503"]))},
        "/openapi.json": {"get": open_operation("openapi", answers(&[("200", "this document", Some(json!({"application/json": {"schema": {"type": "object"}}})))], &[]))},
    });
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "napl sync",
            "version": "2.0.0",
            "description": "The hosted sync service: the wire protocol I-09 v2, the read query I-14 and the sign-in seam C20-v1. A ref name holds slashes and is sent as it is, not percent-encoded. The operator of the server can freeze a project, after which every route that writes its data answers 503 with outcome frozen, or suspend it, after which every project route answers 403 with outcome suspended; reads, sign-in and removing a member go on while frozen, and token revocation in either state. An object upload past the project's storage quota answers 413 with outcome quota-exceeded. A web session lasts eight hours. A request of a client released more than 180 days ago is answered as any other, with a Deprecation and a Link header added; the error response carries them too.",
            "license": {"name": ""},
        },
        "security": [{"bearer": []}],
        "paths": with_client_age(merged(vec![probes, auth_paths(), object_paths(), ref_paths(), tenancy_paths()])),
        "components": {
            "securitySchemes": {"bearer": {"type": "http", "scheme": "bearer"}},
            "responses": {"Error": announced(json!({"description": "a refusal; status and outcome are a fixed pair", "content": json_body("SyncError")}))},
            "parameters": client_age_components()["parameters"],
            "headers": client_age_components()["headers"],
            "schemas": merged(vec![wire_schemas(), error_schemas(), account_schemas()]),
        },
    })
}
