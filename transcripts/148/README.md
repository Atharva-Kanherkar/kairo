# Transcript 148: LiteLLM Response Cache Ignores api_base and api_key

## Overview

This transcript records wire evidence reproducing the response cache isolation failure where LiteLLM's `Cache.get_cache_key()` omits `api_base` and `api_key` from cache key generation (upstream issue [BerriAI/litellm#49551](https://github.com/BerriAI/litellm/issues/49551), open PRs [BerriAI/litellm#49563](https://github.com/BerriAI/litellm/pull/49563) and [BerriAI/litellm#50664](https://github.com/BerriAI/litellm/pull/50664)).

In unpatched LiteLLM (`v1.109.0`):
1. `Cache.get_cache_key()` iterates over `kwargs` provided to `completion()` or `embedding()`.
2. `api_base` and `api_key` are classified as LiteLLM-owned arguments by `is_litellm_owned_kwarg(param)`. Because they are omitted from `ModelParamHelper.get_all_llm_api_params()` (which only lists payload fields like `messages`, `temperature`, `max_tokens`) and omitted from `_ALWAYS_KEYED_PROVIDER_PARAMS`, they are excluded from the hash material.
3. Two requests with identical messages and models directed to completely different backends (`https://backend-a.corp/v1` vs `https://backend-b.corp/v1`) or carrying different tenant credentials (`sk-tenant-1` vs `sk-tenant-2`) produce byte-identical cache keys.
4. When caching is enabled, the second call returns the first backend's or first tenant's cached response as a cache hit (`cache_hit: true`). The request never reaches the second backend, poisoning downstream pipelines and leaking private tenant responses.

Under upstream PR #49563 / #50664:
- `_KEYED_CONNECTION_PARAMS = frozenset({"api_base", "api_key"})` is added to the key material evaluation loop in `Cache.get_cache_key()`.
- Requests with distinct `api_base` or `api_key` values produce distinct cache keys, enforcing destination and tenant boundaries.

## Environment

- Target: LiteLLM `v1.109.0` (commit `cfe0100e1fca613e7b1af27dd1fe4807ca4d1d1a` and upstream `main` `60fc121ce8ab995cb2997e0bbd0a980ee93c627d`)
- Upstream Issue: [BerriAI/litellm#49551](https://github.com/BerriAI/litellm/issues/49551)
- Upstream PR: [BerriAI/litellm#49563](https://github.com/BerriAI/litellm/pull/49563) / [BerriAI/litellm#50664](https://github.com/BerriAI/litellm/pull/50664)
- Python Environment: Python 3.12 (`/Users/atharva/.cache/kr-hunt-1027/venv`)
- Execution Date: 2026-11-29

## Differential Control Ladder

1. **Defect 1 (Cross-backend cache collision)**:
   - Call 1: Backend A (`api_base="https://backend-a.corp/v1"`). Caches response A.
   - Call 2: Backend B (`api_base="https://backend-b.corp/v1"`).
   - Result: Call 2 returns response A with `cache_hit: true` (5/5 runs).
2. **Defect 2 (Cross-tenant credential cache collision)**:
   - Call 1: Tenant 1 (`api_key="sk-tenant-1"`). Caches response for tenant 1.
   - Call 2: Tenant 2 (`api_key="sk-tenant-2"`).
   - Result: Call 2 returns tenant 1's response with `cache_hit: true` (5/5 runs).
3. **Control 1 (Patched cache key isolates backends)**:
   - Input: Call to Backend A followed by call to Backend B with PR fix applied.
   - Result: Backend B generates a distinct cache key and returns response B with `cache_hit: false` (5/5 runs).
4. **Control 2 (Patched cache key isolates tenants)**:
   - Input: Call with Tenant 1 key followed by call with Tenant 2 key under PR fix.
   - Result: Tenant 2 generates a distinct cache key and returns response 2 with `cache_hit: false` (5/5 runs).
5. **Control 3 (Backend cache replay)**:
   - Input: Subsequent call to Backend A with identical parameters.
   - Result: Returns response A with `cache_hit: true` (5/5 runs), demonstrating that valid caching remains functional.
6. **Control 4 (Tenant cache replay)**:
   - Input: Subsequent call with Tenant 1 key.
   - Result: Returns response 1 with `cache_hit: true` (5/5 runs).

## Artifacts in `wire/`

- `defect-cross-backend-cache-poisoning.json`: Captured collision where Backend B receives Backend A's cached response.
- `defect-cross-tenant-cache-poisoning.json`: Captured leak where Tenant 2 receives Tenant 1's private response.
- `control-isolated-backends.json`: Control capture showing distinct cache keys and responses for different `api_base` targets.
- `control-isolated-tenants.json`: Control capture showing distinct cache keys and responses for different `api_key` values.
- `control-backend-cache-replay.json`: Control capture confirming repeat calls to the same backend hit cache.
- `control-tenant-cache-replay.json`: Control capture confirming repeat calls with the same key hit cache.
- `results.json`: 5 of 5 runs producing identical results across all conditions.
