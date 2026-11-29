# 149, LiteLLM Proxy Bypasses allowed_passthrough_routes on Built-in Watsonx and Langfuse Routes

- **Upstream**: Merged PR [BerriAI/litellm#55007](https://github.com/BerriAI/litellm/pull/55007) (`fix(auth): require allowed_passthrough_routes for /watsonx and /langfuse pass-through`, merged 2026-11-29)
- **Tool under test**: LiteLLM `v1.109.0` (commit `cfe0100e1fca613e7b1af27dd1fe4807ca4d1d1a` and upstream `main` `60fc121ce8ab995cb2997e0bbd0a980ee93c627d`)
- **Reproduced**: 2026-11-29, macOS, Python 3.12, module `litellm.proxy.auth.route_checks`

## Bug or not

- **Is the expected behavior really the spec?** Yes. Pass-through routes forward client requests to third-party APIs while attaching proxy-managed credentials (such as Watsonx API keys and Langfuse project credentials). LiteLLM's route access control specification dictates that non-admin virtual keys may access pass-through endpoints only when the route prefix is explicitly granted in `allowed_passthrough_routes`.
- **Have maintainers already ruled on it?** Yes. Merged PR #55007 by maintainers states: "require allowed_passthrough_routes for /watsonx and /langfuse pass-through ... /watsonx and /langfuse pass-through routes use proxy-level credentials, so non-proxy-admin callers should not have unauthenticated access without explicit grants".
- **Is the trigger supported usage?** Yes. Standard non-admin virtual keys created with default empty `allowed_passthrough_routes` metadata or standard LLM permissions.
- **Is a real boundary crossed?** Yes. Authorization and credential isolation boundary. Callers without pass-through grants can invoke `/watsonx/*` and `/langfuse/*` through the proxy, consuming server credentials and accessing upstream resources without authorization.
- **What fix would a maintainer ship?** In `litellm/proxy/auth/route_checks.py`, add `_PROXY_CREDENTIAL_PASS_THROUGH_ROUTES = ("/watsonx", "/langfuse")` to `is_auth_enforced_pass_through_route` so built-in pass-through endpoints require `allowed_passthrough_routes` authorization.
- **Classification**: `bug`

## What breaks

1. Proxy credential hijacking: Non-admin users or compromised virtual keys with zero pass-through entitlements can issue arbitrary requests to `/watsonx/*` and `/langfuse/*`. The proxy automatically injects server-level credentials (`WATSONX_APIKEY` or Langfuse keys), allowing unprivileged callers to consume upstream quotas, invoke hosted models, or access upstream Langfuse observability traces.
2. Authorization bypass: Security policies configured to restrict pass-through endpoints via `allowed_passthrough_routes` fail to enforce access on built-in endpoints because `is_auth_enforced_pass_through_route()` only evaluated dynamic routes registered via `InitPassThroughEndpointHelpers`.
3. Audit and attribution blindness: Because built-in pass-through calls bypass the explicit pass-through grant check, access logs and permission audits do not record or enforce route permission violations for these endpoints.

## Wire evidence

- `defect-watsonx-ungranted-key-bypasses-auth.json`: Ungranted key accessing `/watsonx/v1/deployments` returns HTTP 200 Allowed instead of HTTP 403 Forbidden.
- `defect-langfuse-ungranted-key-bypasses-auth.json`: Ungranted key accessing `/langfuse/api/public/traces` returns HTTP 200 Allowed instead of HTTP 403 Forbidden.
- `control-watsonx-patched-ungranted-key-denied.json`: Control capture confirming patched route check rejects ungranted key on `/watsonx` with HTTP 403 Forbidden.
- `control-langfuse-patched-ungranted-key-denied.json`: Control capture confirming patched route check rejects ungranted key on `/langfuse` with HTTP 403 Forbidden.
- `control-watsonx-granted-key-allowed.json`: Control capture confirming virtual key with `/watsonx` in `allowed_passthrough_routes` is permitted with HTTP 200.
- `control-langfuse-granted-key-allowed.json`: Control capture confirming virtual key with `/langfuse` in `allowed_passthrough_routes` is permitted with HTTP 200.
- `results.json`: 5 of 5 runs reproducing 100% deterministically across all conditions.

## Root cause

In `litellm/proxy/auth/route_checks.py`:
In `RouteChecks.is_auth_enforced_pass_through_route(route, method)`:
```python
def is_auth_enforced_pass_through_route(
    route: str, method: Optional[str] = None
) -> bool:
    from litellm.proxy.pass_through_endpoints.success_handler import (
        InitPassThroughEndpointHelpers,
    )

    pass_through_endpoint = (
        InitPassThroughEndpointHelpers.get_registered_pass_through_route(route=route)
    )
    if pass_through_endpoint is not None:
        return pass_through_endpoint.auth_enforced
    return False
```
Because `/watsonx` and `/langfuse` routes are hardcoded FastAPI routes rather than dynamically registered endpoints in `InitPassThroughEndpointHelpers`, `get_registered_pass_through_route(route)` returns `None`, and `is_auth_enforced_pass_through_route()` returns `False`.
In `RouteChecks.non_proxy_admin_allowed_routes_check()`, ungranted non-admin virtual keys are only checked against `allowed_passthrough_routes` if `is_auth_enforced_pass_through_route()` returns `True`. Consequently, the check was skipped entirely for `/watsonx` and `/langfuse`.

Upstream PR #55007 fixes this by checking:
```python
_PROXY_CREDENTIAL_PASS_THROUGH_ROUTES: tuple = (
    "/watsonx",
    "/langfuse",
)

def is_auth_enforced_pass_through_route(
    route: str, method: Optional[str] = None
) -> bool:
    if any(route.startswith(prefix) for prefix in _PROXY_CREDENTIAL_PASS_THROUGH_ROUTES):
        return True
    ...
```

## Test

- Invariant checker: `proxy_credential_passthrough_route_authorized` in `crates/harness/src/checks.rs`.
- Conformance tests in `crates/harness/tests/conformance.rs`:
  * `litellm_proxy_credential_passthrough_watsonx_bypass_reproduction`
  * `litellm_proxy_credential_passthrough_langfuse_bypass_reproduction`
  * `litellm_proxy_credential_passthrough_watsonx_denied_control`
  * `litellm_proxy_credential_passthrough_langfuse_denied_control`
  * `litellm_proxy_credential_passthrough_watsonx_granted_control`
  * `litellm_proxy_credential_passthrough_langfuse_granted_control`
  * `litellm_proxy_credential_passthrough_matrix_5_runs_reproduce_consistently`
