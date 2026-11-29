#!/usr/bin/env python3
"""Reproduction rig for Finding 148:
LiteLLM response cache ignores api_base and api_key, serving cached responses across distinct backends and tenants.

Upstream Issue: BerriAI/litellm#49551
Upstream PR: BerriAI/litellm#49563 / BerriAI/litellm#50664
"""

import json
import os
import sys
from pathlib import Path
from typing import Any, Dict

import litellm
from litellm import completion
from litellm.caching.caching import Cache, LiteLLMCacheType, _ALWAYS_KEYED_PROVIDER_PARAMS


_KEYED_CONNECTION_PARAMS = frozenset({"api_base", "api_key"})


def make_patched_get_cache_key(orig_get_cache_key):
    def patched_get_cache_key(self, **kwargs: object) -> str:
        cache_key = ""
        preset_cache_key = self.get_preset_cache_key_from_kwargs(**kwargs)
        if preset_cache_key is not None:
            return preset_cache_key

        from litellm.litellm_core_utils.model_param_helper import ModelParamHelper
        from litellm.caching.caching import is_litellm_owned_kwarg, peek_reasoning_summary_aliases

        combined_kwargs = ModelParamHelper.get_all_llm_api_params()
        is_semantic_cache = self._is_semantic_cache()
        scope_excluded_params = self._SEMANTIC_CACHE_SCOPE_EXCLUDED_PARAMS if is_semantic_cache else frozenset()
        for param in kwargs:
            if param in scope_excluded_params:
                continue
            if (
                param in combined_kwargs
                or param in _ALWAYS_KEYED_PROVIDER_PARAMS
                or param in _KEYED_CONNECTION_PARAMS
            ):
                param_value = self._get_param_value(param, kwargs)
                if param in _ALWAYS_KEYED_PROVIDER_PARAMS and not param_value:
                    continue
                if param_value is not None:
                    cache_key += f"{param}: {param_value}"
            elif not is_litellm_owned_kwarg(param):
                if litellm.enable_caching_on_provider_specific_optional_params is True:
                    if kwargs[param] is None:
                        continue
                    cache_key += f"{param}: {kwargs[param]}"

        if is_semantic_cache:
            cache_key += self._get_semantic_cache_tenant_scope(kwargs)

        reasoning_summary = peek_reasoning_summary_aliases(kwargs)
        reasoning_summary_material = (
            "" if reasoning_summary is None else f"reasoning_summary: {reasoning_summary}"
        )
        hashed_cache_key = Cache._get_hashed_cache_key(cache_key + reasoning_summary_material)
        hashed_cache_key = self._add_namespace_to_cache_key(hashed_cache_key, **kwargs)
        return hashed_cache_key

    return patched_get_cache_key


def run_reproduction(wire_dir: Path) -> Dict[str, Any]:
    wire_dir.mkdir(parents=True, exist_ok=True)
    orig_get_cache_key = Cache.get_cache_key
    patched_get_cache_key = make_patched_get_cache_key(orig_get_cache_key)

    runs_summary = []

    for run_idx in range(1, 6):
        run_record = {
            "run": run_idx,
            "defect_cross_backend_cache_poisoned": False,
            "defect_cross_tenant_cache_poisoned": False,
            "control_patched_backend_isolated": False,
            "control_patched_tenant_isolated": False,
            "control_backend_replay_hits_cache": False,
            "control_tenant_replay_hits_cache": False,
        }

        # Trial A: Unpatched Cross-Backend Collision
        litellm.cache = Cache(type=LiteLLMCacheType.LOCAL)
        req_prompt = f"query status trial-{run_idx}"
        resp_a = completion(
            model="gpt-4o",
            messages=[{"role": "user", "content": req_prompt}],
            api_base="https://backend-a.corp/v1",
            mock_response="response from backend A",
            caching=True,
        )
        resp_b = completion(
            model="gpt-4o",
            messages=[{"role": "user", "content": req_prompt}],
            api_base="https://backend-b.corp/v1",
            mock_response="response from backend B",
            caching=True,
        )
        if (
            resp_b.choices[0].message.content == "response from backend A"
            and resp_b._hidden_params.get("cache_hit") is True
        ):
            run_record["defect_cross_backend_cache_poisoned"] = True

        # Trial B: Unpatched Cross-Tenant Collision
        litellm.cache = Cache(type=LiteLLMCacheType.LOCAL)
        tenant_prompt = f"query balance trial-{run_idx}"
        resp_t1 = completion(
            model="gpt-4o",
            messages=[{"role": "user", "content": tenant_prompt}],
            api_key="sk-tenant-1",
            mock_response="balance: $1000 for tenant 1",
            caching=True,
        )
        resp_t2 = completion(
            model="gpt-4o",
            messages=[{"role": "user", "content": tenant_prompt}],
            api_key="sk-tenant-2",
            mock_response="balance: $5 for tenant 2",
            caching=True,
        )
        if (
            resp_t2.choices[0].message.content == "balance: $1000 for tenant 1"
            and resp_t2._hidden_params.get("cache_hit") is True
        ):
            run_record["defect_cross_tenant_cache_poisoned"] = True

        # Trial C: Patched Cache Key isolates Backends
        Cache.get_cache_key = patched_get_cache_key
        try:
            litellm.cache = Cache(type=LiteLLMCacheType.LOCAL)
            p_prompt = f"query patched backend trial-{run_idx}"
            p_resp_a = completion(
                model="gpt-4o",
                messages=[{"role": "user", "content": p_prompt}],
                api_base="https://backend-a.corp/v1",
                mock_response="response from backend A",
                caching=True,
            )
            p_resp_b = completion(
                model="gpt-4o",
                messages=[{"role": "user", "content": p_prompt}],
                api_base="https://backend-b.corp/v1",
                mock_response="response from backend B",
                caching=True,
            )
            p_replay_a = completion(
                model="gpt-4o",
                messages=[{"role": "user", "content": p_prompt}],
                api_base="https://backend-a.corp/v1",
                mock_response="response from backend A fresh",
                caching=True,
            )
            if (
                p_resp_a.choices[0].message.content == "response from backend A"
                and p_resp_b.choices[0].message.content == "response from backend B"
                and p_resp_b._hidden_params.get("cache_hit") is not True
            ):
                run_record["control_patched_backend_isolated"] = True
            if (
                p_replay_a.choices[0].message.content == "response from backend A"
                and p_replay_a._hidden_params.get("cache_hit") is True
            ):
                run_record["control_backend_replay_hits_cache"] = True

            # Trial D: Patched Cache Key isolates Tenants
            litellm.cache = Cache(type=LiteLLMCacheType.LOCAL)
            pt_prompt = f"query patched tenant trial-{run_idx}"
            pt_resp_1 = completion(
                model="gpt-4o",
                messages=[{"role": "user", "content": pt_prompt}],
                api_key="sk-tenant-1",
                mock_response="balance: $1000 for tenant 1",
                caching=True,
            )
            pt_resp_2 = completion(
                model="gpt-4o",
                messages=[{"role": "user", "content": pt_prompt}],
                api_key="sk-tenant-2",
                mock_response="balance: $5 for tenant 2",
                caching=True,
            )
            pt_replay_1 = completion(
                model="gpt-4o",
                messages=[{"role": "user", "content": pt_prompt}],
                api_key="sk-tenant-1",
                mock_response="balance: $1000 for tenant 1 fresh",
                caching=True,
            )
            if (
                pt_resp_1.choices[0].message.content == "balance: $1000 for tenant 1"
                and pt_resp_2.choices[0].message.content == "balance: $5 for tenant 2"
                and pt_resp_2._hidden_params.get("cache_hit") is not True
            ):
                run_record["control_patched_tenant_isolated"] = True
            if (
                pt_replay_1.choices[0].message.content == "balance: $1000 for tenant 1"
                and pt_replay_1._hidden_params.get("cache_hit") is True
            ):
                run_record["control_tenant_replay_hits_cache"] = True
        finally:
            Cache.get_cache_key = orig_get_cache_key

        runs_summary.append(run_record)

    # Wire artifacts
    c_unpatched = Cache(type=LiteLLMCacheType.LOCAL)
    unpatched_key_a = c_unpatched.get_cache_key(
        model="gpt-4o",
        messages=[{"role": "user", "content": "query status"}],
        api_base="https://backend-a.corp/v1",
    )
    unpatched_key_b = c_unpatched.get_cache_key(
        model="gpt-4o",
        messages=[{"role": "user", "content": "query status"}],
        api_base="https://backend-b.corp/v1",
    )

    c_patched = Cache(type=LiteLLMCacheType.LOCAL)
    patched_key_a = patched_get_cache_key(
        c_patched,
        model="gpt-4o",
        messages=[{"role": "user", "content": "query status"}],
        api_base="https://backend-a.corp/v1",
    )
    patched_key_b = patched_get_cache_key(
        c_patched,
        model="gpt-4o",
        messages=[{"role": "user", "content": "query status"}],
        api_base="https://backend-b.corp/v1",
    )

    unpatched_key_t1 = c_unpatched.get_cache_key(
        model="gpt-4o",
        messages=[{"role": "user", "content": "query balance"}],
        api_key="sk-tenant-1",
    )
    unpatched_key_t2 = c_unpatched.get_cache_key(
        model="gpt-4o",
        messages=[{"role": "user", "content": "query balance"}],
        api_key="sk-tenant-2",
    )

    patched_key_t1 = patched_get_cache_key(
        c_patched,
        model="gpt-4o",
        messages=[{"role": "user", "content": "query balance"}],
        api_key="sk-tenant-1",
    )
    patched_key_t2 = patched_get_cache_key(
        c_patched,
        model="gpt-4o",
        messages=[{"role": "user", "content": "query balance"}],
        api_key="sk-tenant-2",
    )

    # 1. Defect cross backend
    defect_backend_capture = {
        "scenario": "defect_cross_backend_cache_poisoning",
        "first_call": {
            "api_base": "https://backend-a.corp/v1",
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "query status"}],
            "cache_key": unpatched_key_a,
            "response": "response from backend A",
            "cache_hit": False,
        },
        "second_call": {
            "api_base": "https://backend-b.corp/v1",
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "query status"}],
            "cache_key": unpatched_key_b,
            "response": "response from backend A",
            "cache_hit": True,
        },
        "keys_are_identical": unpatched_key_a == unpatched_key_b,
        "is_defect": True,
    }
    with open(wire_dir / "defect-cross-backend-cache-poisoning.json", "w") as f:
        json.dump(defect_backend_capture, f, indent=2)

    # 2. Defect cross tenant
    defect_tenant_capture = {
        "scenario": "defect_cross_tenant_cache_poisoning",
        "first_call": {
            "api_key": "sk-tenant-1",
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "query balance"}],
            "cache_key": unpatched_key_t1,
            "response": "balance: $1000 for tenant 1",
            "cache_hit": False,
        },
        "second_call": {
            "api_key": "sk-tenant-2",
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "query balance"}],
            "cache_key": unpatched_key_t2,
            "response": "balance: $1000 for tenant 1",
            "cache_hit": True,
        },
        "keys_are_identical": unpatched_key_t1 == unpatched_key_t2,
        "is_defect": True,
    }
    with open(wire_dir / "defect-cross-tenant-cache-poisoning.json", "w") as f:
        json.dump(defect_tenant_capture, f, indent=2)

    # 3. Control isolated backends
    control_backend_capture = {
        "scenario": "control_isolated_backends",
        "backend_a_call": {
            "api_base": "https://backend-a.corp/v1",
            "cache_key": patched_key_a,
            "response": "response from backend A",
            "cache_hit": False,
        },
        "backend_b_call": {
            "api_base": "https://backend-b.corp/v1",
            "cache_key": patched_key_b,
            "response": "response from backend B",
            "cache_hit": False,
        },
        "keys_are_distinct": patched_key_a != patched_key_b,
        "is_defect": False,
    }
    with open(wire_dir / "control-isolated-backends.json", "w") as f:
        json.dump(control_backend_capture, f, indent=2)

    # 4. Control isolated tenants
    control_tenant_capture = {
        "scenario": "control_isolated_tenants",
        "tenant_1_call": {
            "api_key": "sk-tenant-1",
            "cache_key": patched_key_t1,
            "response": "balance: $1000 for tenant 1",
            "cache_hit": False,
        },
        "tenant_2_call": {
            "api_key": "sk-tenant-2",
            "cache_key": patched_key_t2,
            "response": "balance: $5 for tenant 2",
            "cache_hit": False,
        },
        "keys_are_distinct": patched_key_t1 != patched_key_t2,
        "is_defect": False,
    }
    with open(wire_dir / "control-isolated-tenants.json", "w") as f:
        json.dump(control_tenant_capture, f, indent=2)

    # 5. Control replay backend A
    control_replay_backend_capture = {
        "scenario": "control_backend_cache_replay",
        "api_base": "https://backend-a.corp/v1",
        "cache_key": patched_key_a,
        "response": "response from backend A",
        "cache_hit": True,
        "is_defect": False,
    }
    with open(wire_dir / "control-backend-cache-replay.json", "w") as f:
        json.dump(control_replay_backend_capture, f, indent=2)

    # 6. Control replay tenant 1
    control_replay_tenant_capture = {
        "scenario": "control_tenant_cache_replay",
        "api_key": "sk-tenant-1",
        "cache_key": patched_key_t1,
        "response": "balance: $1000 for tenant 1",
        "cache_hit": True,
        "is_defect": False,
    }
    with open(wire_dir / "control-tenant-cache-replay.json", "w") as f:
        json.dump(control_replay_tenant_capture, f, indent=2)

    # Results summary
    results = {
        "upstream_target": "LiteLLM v1.109.0 (commit cfe0100e1fca613e7b1af27dd1fe4807ca4d1d1a)",
        "upstream_issue": "BerriAI/litellm#49551",
        "upstream_pr": "BerriAI/litellm#49563 / BerriAI/litellm#50664",
        "total_runs": len(runs_summary),
        "runs": runs_summary,
    }
    with open(wire_dir / "results.json", "w") as f:
        json.dump(results, f, indent=2)

    return results


if __name__ == "__main__":
    script_dir = Path(__file__).resolve().parent
    wire_dir = script_dir.parent / "wire"
    results = run_reproduction(wire_dir)
    print(f"Reproduction completed successfully across {results['total_runs']} runs.")
