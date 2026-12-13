# Acceptance

This file has two parts: the requirements of `docs/SPEC.md` (first build),
then a clearly separated "Version 2" section for `docs/design-v2.md`.

Status values: **Pass (fakes)** — implemented and proven by automated tests
against fakes; **Partial** — implemented with a stated gap; **Gated** —
refuses explicitly until verified. A status here is about automated tests
against fakes. It never claims live compatibility. The live runs that were
authorized and performed on 12 December 2026 are recorded in
`docs/progress.md` and `docs/upstream-contracts.md`; live validation of
the second build is in `docs/live-validation.md`.

Test files: `L` = `crates/application/tests/lifecycle.rs`, `F` =
`…/application/tests/factory.rs`, `FO` = `…/application/tests/finops.rs`,
`C` = `…/application/tests/chat.rs`, `U` =
`crates/adapters-scaleway/tests/upstream.rs`, `I` =
`crates/test-support/tests/isolation.rs`, `S` =
`crates/adapters-local/tests/sqlite.rs`, `P` =
`crates/mcp-server/tests/parity.rs`, `CLI` = `crates/cli/tests/cli.rs`.
Version 2 adds: `SV` = `…/application/tests/service.rs`, `B` =
`…/application/tests/budget.rs`, `SUP` =
`…/application/tests/supervisor.rs`, `CA` =
`…/application/tests/catalog.rs`, `D` =
`…/application/tests/delegate.rs`, `G` = `…/application/tests/guest.rs`,
`A` = `…/application/tests/apps.rs`, `AG` = `crates/cli/tests/agents.rs`.

## Acceptance gates

| Gate | Status | Evidence |
|---|---|---|
| AC-1 Discovery reports actual capabilities without mutation | Pass (fakes) | U `disc_05_discover_reports_capabilities_without_any_tool_call`; I `disc_05_discovery_through_the_real_child_path_reports_and_never_calls_a_tool`; CLI `ac_1_discover_through_the_binary_reports_capabilities_without_mutation` |
| AC-2 Nemotron deploys through ordered fallback with verified rollback | Pass (fakes); fallback to a second candidate was not exercised live | L `life_04_l40s1_out_of_stock_then_l40s2_succeeds`, `life_04_both_l40s_fail_then_h100_succeeds`, `inv_2_no_next_candidate_before_verified_cleanup`, `inv_7_fixed_snapshot_and_zone_never_change_during_fallback` |
| AC-3 Build, capture and restore work and record provenance | Pass (fakes); recipes partly gated | F `build_01_build_and_capture_records_provenance_then_destroys_the_runtime`, `art_02_restore_creates_a_disposable_volume_and_never_touches_the_snapshot`, `art_03_upgrades_create_new_artifacts_with_lineage` |
| AC-4 Protected and foreign artifacts cannot be deleted | Pass (fakes) | F `art_03_artifact_deletion_refuses_protected_referenced_and_unauthorized`; L `inv_3_retained_volume_and_protected_snapshot_are_untouched`, `inv_3_foreign_resources_are_ignored_and_untouched`; U `art_03_the_runtime_session_cannot_delete_a_snapshot` |
| AC-5 FinOps separates actual, estimated and stale; plan/apply enforces ownership | Pass (fakes) | FO `fin_02_actual_estimated_and_forecast_stay_separate`, `fin_06_stale_data_is_reported_as_stale`, `fin_05_expired_plan_and_changed_conditions_are_not_applied` |
| AC-6 CLI and local MCP use identical policy | Pass (fakes) | P `ac_6_cli_path_and_mcp_path_apply_the_same_policy_and_errors` |
| AC-7 Skills install only on request | Pass | CLI `skill_03_skills_install_only_on_request_and_never_overwrite` |
| AC-8 No live billable test ran without authorization | Pass | Every live run was made on the owner's explicit authorization and is listed in `docs/progress.md`. CI has no credential |

## Invariants

| ID | Status | Evidence |
|---|---|---|
| INV-1 | Pass (fakes) | L: every `life_04_*`, `life_07_*` test ends with zero billable resources or a flagged `CleanupIncomplete` |
| INV-2 | Pass (fakes) | L `life_05_partial_cleanup_failure_keeps_ids_and_blocks_new_work`, `inv_2_no_next_candidate_before_verified_cleanup` |
| INV-3 | Pass (fakes) | L `inv_3_*`, `cat_05_*`; F `art_03_*` |
| INV-4 | Pass (fakes); tool names and input schemas verified against a running `scw` 2.68.0 | U `disc_03_schema_drift_and_missing_tools_are_reported_per_operation`; `contract.rs` unit tests; `docs/upstream-contracts.md` |
| INV-5 | Pass (fakes) | L `inv_5_no_secret_reaches_state_progress_or_errors`; P `mcp_04_results_carry_phase_resources_warnings_and_never_secrets`; `redact.rs` tests |
| INV-6 | Pass | No prompt exists in the code; chat reads only chat input |
| INV-7 | Pass (fakes) | L `inv_7_fixed_snapshot_and_zone_never_change_during_fallback`. Amended by design v2 for image-based services: see Version 2, "Ordered hardware and zone fallback" |
| INV-8 | Pass (fakes) | FO `fin_02_*`; domain `totals_never_mix_actual_and_estimated` |
| INV-9 | Pass (fakes) | F `inv_9_a_gated_step_is_unsupported_and_never_a_success`; L `disc_05_missing_capability_fails_preflight_before_any_mutation` |

## Requirements

| ID | Status | Evidence |
|---|---|---|
| DISC-01 | Pass (fakes) | `launcher.rs` tests `serve_arguments_are_stdio_and_filtered`, `untrusted_binary_paths_are_refused`; I argv assertions |
| DISC-02 | Pass (fakes) | U `disc_02_negotiates_the_stateless_revision_without_initialize`, `disc_02_a_server_without_server_discover_gets_the_legacy_handshake`, `disc_02_pagination_is_followed_to_the_end` |
| DISC-03 | Pass (fakes); schemas verified against `scw` 2.68.0, error wording unverified live (`docs/upstream-contracts.md`) | U `disc_03_*`, `life_04_tool_errors_are_classified_structurally`, `disc_03_malformed_and_unknown_results_are_rejected` |
| DISC-04 | Pass (fakes) | U `disc_04_inventory_uses_only_the_read_only_session` |
| DISC-05 | Pass (fakes) | U `disc_05_*`; L `disc_05_missing_capability_fails_preflight_before_any_mutation` |
| SEC-01 | Pass | `credentials.rs` tests; U `sec_01_scope_validation_checks_project_and_organization`; config tests `placeholders_values_and_relative_paths_are_rejected` |
| SEC-02 | Pass (fake child); read-only calls ran through the isolated child on 12 December 2026 (`docs/progress.md`), isolation itself is asserted by the fake-child tests only | I `sec_02_child_gets_a_cleared_environment_plus_the_allowlist`, `sec_02_version_check_runs_without_credentials`, `sec_02_missing_credentials_fail_before_the_child_starts`; U `life_07_a_read_without_a_response_is_a_timeout_and_the_session_restarts` |
| SEC-03 | Pass | stdio only; I asserts no HTTP argument; no HTTP transport for the local server |
| SEC-04 | Pass (mocks) | `ssh.rs` tests `host_identity_is_always_verified`; F `sec_04_a_changed_host_key_stops_the_build_at_once`; inference `sec_04_*`; domain `plain_http_needs_explicit_acceptance` |
| SEC-05 | Pass (fakes) | P `mcp_01_untrusted_arguments_are_validated_strictly`; U `sec_05_a_created_server_without_our_name_is_not_trusted`; domain ID tests |
| CAT-01 | Pass | S `a_deployed_revision_is_immutable`; FO `cat_01_register_keeps_identical_content_and_versions_changes` |
| CAT-02 | Partial | Artifact type and import defaults pass (F, FO `cat_03_*`). Multi-volume manifest capture is refused, not implemented |
| CAT-03 | Pass (fakes) | FO `cat_03_inventory_marks_ownership_without_claiming_foreign_resources` |
| CAT-04 | Pass | S all; L `cat_04_intent_is_journaled_before_each_mutation_and_ids_right_after`; CLI `cat_04_state_backup_and_export_never_overwrite` |
| CAT-05 | Pass (fakes) | domain `ownership.rs` tests; L `cat_05_*`; format in `docs/lifecycle.md` |
| CFG-01 | Pass | `adapters-local/src/config.rs`; CLI sandbox uses the XDG locations |
| CFG-02 | Pass | `unknown_keys_are_rejected`; domain `contradictions_are_rejected` |
| CFG-03 | Pass | `valid_config_uses_spec_default_timeouts`; L timeouts on the fake clock |
| CFG-04 | Pass | `example_config_is_rejected_until_placeholders_are_filled`, `example_nemotron_manifest_carries_the_reference_values` |
| CONC-01 | Pass (one machine) | L `conc_01_*`; S `leases_exclude_other_processes`, `a_dead_local_holder_is_recovered_and_flags_reconciliation` |
| OPS-01 | Pass | FO `ops_01_*` (replay, error replay, cancel, interrupted sweep) |
| LIFE-01 | Pass (fakes) | L `life_01_plan_mode_makes_no_mutation_and_reports_unknowns`, `life_01_preflight_rejects_missing_snapshot_scope_and_secret` |
| LIFE-02 | Pass (fakes) | config test of the example manifest; L fallback tests |
| LIFE-03 | Pass (fakes); create, boot, snapshot, restore and delete ran live on 12 December 2026 (`docs/upstream-contracts.md`) | L `life_03_first_gpu_succeeds`; U `life_03_create_from_snapshot_sends_exact_verified_arguments`, `life_03_ip_is_allocated_attached_to_the_server_when_upstream_allows` |
| LIFE-04 | Pass (fakes) | L `life_04_*`; domain `only_capacity_and_proven_incompatibility_try_the_next_candidate`; parser `capacity_is_recognized_by_its_identifier_not_by_status` |
| LIFE-05 | Pass (fakes) | L `life_05_*`; U `life_05_delete_server_never_cascades`, `life_05_absence_needs_both_not_found_and_a_list_without_the_id` |
| LIFE-06 | Pass (fakes) | L `life_06_*`, `od_6_formerly_ready_runtime_found_stopped_is_reported_never_deleted` |
| LIFE-07 | Pass (fakes); no guarantee across SIGKILL | L `life_07_*`; U `life_07_a_mutation_without_a_response_is_ambiguous_never_a_clean_failure` |
| BUILD-01 | Pass (fakes) | F `build_01_*`, `build_02_prerequisite_failure_applies_the_cleanup_policy` |
| BUILD-02 | Pass (mock guests) | installers `build_02_registry_get_and_list` and the recipe tests |
| BUILD-03 | Partial / Gated | `crates/installers/tests/inference_snap.rs` (25 tests). Install, documented keys, validation pass on mock guests. `engine`, `model`, `auth_proxy`, non-loopback host are gated (`docs/installers.md`). Never run on a live guest |
| BUILD-04 | Partial / Gated | `crates/installers/tests/anbox.rs` (17 tests). Node preparation, capture and restore are gated; F `build_04_cloning_gate_refuses_capture_before_any_mutation`. Never run on a live guest |
| ART-01 | Pass (fakes) | F `art_01_*` |
| ART-02 | Pass (fakes) | F `art_02_*`; L `art_02_retained_volume_attachment_must_be_exclusive` |
| ART-03 | Pass (fakes) | F `art_03_*` |
| FIN-01 | Pass (fakes) | FO `fin_01_missing_billing_is_unavailable_and_nothing_is_invented`; U billing parsing |
| FIN-02 | Pass | FO `fin_02_*`; domain `money.rs` tests |
| FIN-03 | Partial | FO `fin_03_idle_needs_evidence_and_foreign_resources_get_no_action`. No telemetry source exists for plain environments, so their idle state is always unknown. Service instances have an idle rule (Version 2) |
| FIN-04 | Pass (fakes) | L `fin_04_unevaluable_hard_limit_fails_closed_before_the_expensive_mutation`; FO `fin_04_*`; domain `policy.rs` tests |
| FIN-05 | Pass (fakes) | FO `fin_05_*` |
| FIN-06 | Partial | FO `fin_06_*`. `monitor` has no installable worker; it runs while the CLI runs. Enforcement is the version 2 supervisor, an explicit process with an optional systemd user unit |
| FIN-07 | Pass (fakes) | FO history assertion in `fin_05_plan_is_read_only_expires_and_needs_authorization`; CLI `costs`, `optimize --dry-run`, `monitor` |
| CHAT-01 | Pass (fakes) | FO `chat_01_connect_reuses_the_runtime_and_warns_about_plain_http_every_session` |
| CHAT-02 | Pass (mocks) | L `chat_02_*`; inference `chat_02_*`; `progress.rs` spinner / log lines |
| CHAT-03 | Pass (mocks) | inference `chat_03_*` (SSE and stream, 60+ tests); C `chat_03_*` |
| CHAT-04 | Pass (fakes) | `chat.rs` `chat_04_local_commands_are_recognized_and_never_messages`; C `chat_04_*` |
| CHAT-05 | Pass | C `chat_05_oversized_input_is_refused_locally`; `chat_05_history_is_bounded` |
| CLI-01 | Pass | CLI `cli_01_help_and_version_work_and_list_every_command` |
| CLI-02 | Pass | same test |
| CLI-03 | Pass (fake child) | CLI `cli_03_*` |
| CLI-04 | Pass | `exit_codes_are_distinct_and_nonzero`; README and `docs/lifecycle.md` |
| MCP-01 | Pass | P `mcp_01_the_server_speaks_mcp_over_a_real_transport`, `mcp_01_untrusted_arguments_are_validated_strictly` |
| MCP-02 | Pass | P `mcp_02_03_exactly_the_specified_tools_exist_with_strict_schemas`: the 22 tools of the spec, unchanged, plus the 22 of design v2 and the 6 `inference_*` tools (50) |
| MCP-03 | Pass | same |
| MCP-04 | Pass | P `mcp_04_*`; `plan_optimization` and `cancel_operation` take no request ID (neither mutates the cloud) |
| SKILL-01 | Pass | sixteen `skills/<name>/SKILL.md` (eight from the first build, seven added by version 2, `inference-snap-builder`); CLI `skill_02_*` counts 16 on disk and 16 embedded |
| SKILL-02 | Pass | CLI `skill_02_every_skill_has_the_required_sections_and_no_credentials` |
| SKILL-03 | Partial | CLI `skill_03_*`. `skills install` knows only the Claude Code directory; other agents need `--dir`. `agent install` (Version 2) covers the four agents |
| QA-01 | Pass | workspace lints deny `unwrap`, `expect`, `panic`, `todo`; `unsafe` forbidden; release gates |
| QA-02 | Partial | Linux only was built and tested |
| QA-03 | Pass | every test uses fakes; no network beyond loopback |

## Release gates

See the final report for the actual output of this build. Commands:

```
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo build --locked --release
```

## Open decisions (spec 12)

| ID | State |
|---|---|
| OD-1 | Resolved by discovery against `scw` 2.68.0 on 12 December 2026 (`docs/upstream-contracts.md`); still checked at runtime |
| OD-2 | Implemented; `discover`, `instance list` and `costs` ran through the isolated child on 12 December 2026 (`docs/progress.md`). A strictly confined snap `scw` needs `XDG_STATE_HOME` moved (`docs/troubleshooting.md`) |
| OD-3 | Recipe only; capture gated |
| OD-4 | Only documented keys; the rest gated |
| OD-5 | Unavailable until discovered or configured |
| OD-6 | Decided and implemented |
| OD-7 | Decided: `docs/lifecycle.md` |
| OD-8 | Decided: `docs/lifecycle.md`, README |
| OD-9 | Implemented: keep a healthy runtime, warn about billing |

---

# Version 2 (design v2)

Contract: `docs/design-v2.md`. Deviations from it: its section 11.

Status values in this section:

| Status | Meaning |
|---|---|
| **Implemented + tested with fakes** | The code exists and automated tests against fakes prove the stated behaviour |
| **Implemented, see live validation** | As above, and the behaviour depends on the real provider or a real guest; what was observed live is in `docs/live-validation.md` |
| **Partial** | Implemented with a stated gap |
| **Not implemented** | Absent, or accepted in input but without effect |

No row claims live validation. Tests named below run against the fake
cloud, the fake upstream MCP server and mock guests (QA-03).

## Infrastructure management

| Area | Status | Evidence and limits |
|---|---|---|
| Instances: create, inspect, start, stop, delete | Implemented, see live validation | Typed lifecycle. Create: SV `svc_end_to_end_*`, L `life_03_*`. Stop and start: `Lifecycle::suspend_runtime` / `resume_runtime`, SV `svc_end_to_end_stop_mode_*`, `svc_a_failed_stop_leaves_the_instance_ready`. Delete with verified absence: L `life_05_*`. Inspect: `instance list`, `service status` |
| Instances: restart (reboot), modify | Partial | No typed operation. Only through delegation (`resource manage`, class `action` or `update`), with the ownership check: D `a_server_of_an_owned_deployment_is_owned_by_record_and_marker`. SUP `gate_cost_raising_updates_pass_the_budget_gate` |
| Block storage and volumes | Partial | Typed: attach, detach, delete, label inside the lifecycle; restore a volume from a snapshot (F `art_02_*`). Create, resize and free-standing attach or detach only through delegation. Multi-volume capture is refused (CAT-02) |
| Images | Partial | Used as a service or environment base by label. Listing only through delegation (`resource list image`); no typed image command. D `list_maps_a_kind_to_its_discovered_list_tool` |
| Snapshots | Implemented, see live validation | Capture, register, import, restore, delete with protection: F `art_*`; SV `svc_artifact_capture_publishes_a_ready_instance_and_brings_it_back` |
| IPs | Partial | Typed allocate, attach and delete inside the lifecycle only. Anything else through delegation |
| Private networks, security groups, SSH keys | Partial | Delegation only: `resource list private-network \| security-group \| ssh-key`, `resource manage`. No native typed command (design section 8 named them). Default policy allows mutations in `vpc`, `ipam`, `instance` and `iam ssh-key`: D `policy_configuration_narrows_what_is_allowed`, `denied_namespaces_never_reach_the_upstream` |
| Other resources through delegation | Implemented + tested with fakes | D all 20 tests, among them `every_recorded_tool_gets_a_class_and_nothing_destructive_is_below_delete` (over the recorded tool list of `scw` 2.68.0), `schema_validation_rejects_before_the_call_and_before_the_gate`, `reads_use_the_read_only_session_and_never_a_mutation_session`, `mutations_use_a_session_of_the_tools_namespace_only`, `results_are_sanitized_and_bounded`. Delegated calls were not run live |
| Discover, create, inspect, modify, attach, detach, start, stop, restart, delete as verbs | Partial | Every verb is reachable: typed where listed above, otherwise by delegation with verb classification. Delegated calls are single calls: no journal, no compensation, no dependency tracking |

## Provisioning

| Area | Status | Evidence and limits |
|---|---|---|
| Ordered hardware fallback | Implemented + tested with fakes | SV `life_04_hardware_fallback_on_capacity_selects_the_next_candidate`; L `life_04_*`. Not exercised live (`docs/upstream-contracts.md`) |
| Zone fallback (INV-7 as amended) | Implemented + tested with fakes | SV `inv_7_zone_fallback_happens_for_an_image_base_after_capacity_exhaustion`, `svc_snapshot_base_runs_start_and_health_only_and_never_changes_zone`, `svc_capacity_exhausted_everywhere_fails_and_leaves_nothing`; CA `inv_7_a_zonal_base_refuses_hardware_that_lists_zones` |
| Budget-skipped candidates | Implemented + tested with fakes | SV `svc_a_candidate_refused_by_budget_is_skipped_for_a_cheaper_one`, `svc_all_candidates_refused_is_policy_refused_and_nothing_is_provisioned` |
| Capacity discovery | Partial | Availability, hourly price and GPU count per type and zone from product metadata, shown by `service estimate`. Unknown when the upstream tool does not expose it |
| Quota discovery | Not implemented | Quotas are not read. A quota error is only classified when it happens (`adapters-scaleway/src/parse.rs`) |
| Ownership tracking | Implemented + tested with fakes | Marker and journal (L `cat_05_*`); `delegated.resource` records (D `a_resource_created_through_delegation_is_then_owned`) |
| Dependency tracking | Partial | Catalog references (CA `cat_v2_removal_is_refused_while_something_refers_to_the_entry`), artifact references including a snapshot retained by an instance (F `art_03_*`; `artifact_references` in `factory.rs`), deployment → attempt → resource. No dependency graph for resources created through delegation |
| Idempotent operations | Implemented + tested with fakes | SV `ops_01_service_mutations_are_durable_and_replay_for_a_repeated_request_id`; S `operations_are_idempotent_by_request_id_and_cancellable`; CA `cat_v2_a_stored_name_and_version_is_immutable`. `service exec` is not replayable, by design |
| Transactional provisioning with compensation | Implemented + tested with fakes | SV `inv_1_a_failure_during_install_destroys_the_runtime_and_releases_the_reservation`, `inv_1_an_unhealthy_application_is_never_ready_and_leaves_nothing`, `life_05_incomplete_cleanup_after_a_failed_install_keeps_the_exit_code`. Does not cover delegated creates |
| Crash recovery and reconciliation | Implemented + tested with fakes | SUP `sup_instances_left_mid_operation_by_a_crash_are_reported_and_failed_only_when_provably_gone`, `sup_a_crashed_deploy_s_reservation_is_released_when_its_instance_is_settled`, `sup_a_reservation_left_by_a_crashed_deploy_expires_and_stops_counting`, `sup_unresolved_cleanup_and_orphans_are_reported_and_never_cleaned`; SV `life_06_reconcile_reports_a_suspended_service_runtime_as_suspended_not_broken`. Limits: recovery of service instances runs only in a supervisor tick; an instance left in `resuming` can only be destroyed (its snapshot is kept); no guarantee across SIGKILL or a lost machine (LIFE-07) |
| Protection of foreign resources | Implemented + tested with fakes | D `a_foreign_mutation_is_refused_without_confirm_foreign_and_allowed_with_it`, `a_destructive_call_without_an_identifier_needs_confirmation`, `a_protected_artifact_is_never_deleted_or_updated_even_with_confirm_foreign`; L `inv_3_*`; CA `inv_3_the_catalog_never_removes_an_artifact` |

## Application execution

| Area | Status | Evidence and limits |
|---|---|---|
| Shell commands and scripts | Implemented, see live validation | G `guest_run_argv_stays_an_argument_vector_and_needs_no_file`, `guest_run_reports_a_guest_side_timeout`, `guest_run_refuses_bad_requests_before_anything_reaches_the_guest`, `sec_05_run_output_is_sanitized_and_bounded` |
| Packages and snaps | Implemented + tested with fakes | A `app_engine_packages_snaps_and_containers_use_exact_argument_vectors`, `sec_05_hostile_names_are_rejected_before_anything_reaches_the_guest` |
| Inference snaps | Partial | Recipe `inference-snap`: install, documented keys and validation pass on mock guests; `engine`, `model`, `auth_proxy` and a non-loopback host are gated (`docs/installers.md`). SV `svc_a_recipe_application_is_installed_on_an_image_and_finalized_on_a_snapshot` |
| OCI containers | Implemented + tested with fakes | Docker only; `docker.io` is installed with apt when missing. A `app_engine_docker_is_not_installed_when_it_is_present`. No other container engine |
| Anbox | Partial | Recipe `anbox-cloud-appliance`: node preparation, capture and restore are gated; the example application sets `capture.supported = false` (`docs/installers.md`, `catalog/application-anbox.toml`) |
| Custom workflows | Implemented + tested with fakes | Ordered `[[install.steps]]`, start, stop, jobs: A `app_engine_installs_in_the_contract_order_and_delegates_to_the_recipe`, `app_engine_a_failing_step_fails_the_install_with_its_name_and_a_bounded_message`, `app_engine_a_cancelled_install_stops_between_steps` |
| Upload and download | Implemented + tested with fakes | G `guest_upload_is_bounded_and_validated`, `guest_download_refuses_overwrite_and_oversize`; `ssh.rs` `transfers_stream_through_the_child_with_mode_and_byte_cap` |
| Synchronous and asynchronous execution | Implemented + tested with fakes | G `guest_job_lifecycle_running_then_succeeded_is_recorded`, `guest_job_script_and_env_are_files_and_the_wrapper_argv_is_constant` |
| Persistent processes | Implemented + tested with fakes | G `guest_job_persistent_is_a_systemd_unit`. The unit and the helper script were not run on a real guest by the tests |
| Status, logs, cancel, timeouts | Implemented + tested with fakes | G `guest_job_failed_timed_out_and_unknown_states`, `guest_job_logs_page_by_byte_offsets`, `guest_job_cancel_sends_the_grace_period_and_reads_the_state`, `guest_job_remove_refuses_a_running_job_and_marks_the_record` |
| Health checks | Implemented + tested with fakes | `command`, `http`, `tcp`, on the guest's loopback: G `guest_probes_run_on_the_guest_against_loopback`, `guest_wait_healthy_retries_on_the_clock`; A `app_engine_health_*` |
| Secret injection | Implemented + tested with fakes | G `inv_5_run_env_values_reach_the_guest_only_in_a_0600_file_that_is_removed`; A `inv_5_secret_values_never_reach_argv_logs_or_results`, `inv_5_a_failing_step_does_not_leak_the_secret_it_printed`. Limits in `docs/security.md` (redaction by value needs 4 characters; job logs by pattern only; a persistent job keeps its env file) |
| Endpoint discovery | Implemented + tested with fakes | A `app_engine_idle_probe_endpoints_start_and_stop`; endpoints of an instance are built from the application's `[[endpoints]]`, the public IPv4 and what a recipe discovers |
| Tunnels | Partial | CLI only (`service tunnel`), foreground. No MCP tool. G `guest_tunnel_passes_through_and_closes`; `ssh.rs` `tunnel_arguments_verify_the_host_and_bind_loopback_only` |
| Chat with a service | Partial | A service's `[chat]` section is compiled into its environment, but `chat` takes an environment and does not attach to a service instance; chat does not record a use on an instance (design section 5 lists it) |

## Unified catalog

| Area | Status | Evidence and limits |
|---|---|---|
| Entity types: hardware, application, service | Implemented + tested with fakes | CA `cat_v2_every_example_manifest_parses_validates_and_registers`, `cat_v2_manifests_are_parsed_strictly`, `cat_v2_service_references_must_resolve` |
| Entity type: artifact | Partial | Read-only in the catalog (list, search, show). Artifacts are registered by build, capture and `artifact import`, deleted by `artifact delete`; `catalog register`, `import`, `export` and `remove` do not handle them. CA `inv_3_the_catalog_never_removes_an_artifact` |
| Budgets in the catalog | Implemented + tested with fakes | A fifth manifest kind: CA `cat_v2_budget_manifests_are_stored_as_policies_keyed_by_scope` |
| Register, validate | Implemented + tested with fakes | CA `cat_v2_validate_writes_nothing_and_reports_what_register_would_do`, `cat_v2_local_files_are_embedded_at_registration`, `cat_v2_file_references_are_bounded_and_stay_inside_the_manifest_directory`, `inv_5_a_secret_value_in_a_manifest_is_refused_and_not_echoed` |
| Import, export | Implemented + tested with fakes | CA `cat_v2_export_and_import_round_trip_without_overwriting`; CLI `v2_every_shipped_catalog_manifest_validates_and_imports`. CLI only (local paths) |
| Discover, search | Implemented + tested with fakes | CA `cat_v2_search_matches_names_descriptions_tags_and_hardware`; P `v2_catalog_register_search_get_are_the_same_through_mcp_and_the_facade` |
| Version | Implemented + tested with fakes | CA `cat_v2_a_stored_name_and_version_is_immutable`. Budgets are not versioned: one policy per scope, replaced |
| Remove | Implemented + tested with fakes | CA `cat_v2_removal_is_refused_while_something_refers_to_the_entry` |

## Service lifecycle

| Area | Status | Evidence and limits |
|---|---|---|
| Every stage: discover, estimate, provision, initialize, validate, consume, suspend, resume, destroy | Implemented, see live validation | SV `svc_end_to_end_stop_mode_discover_estimate_deploy_execute_suspend_resume_destroy`; P `v2_service_lifecycle_is_the_same_through_mcp_and_the_facade` |
| Both strategies: install on a clean image; boot from a prepared artifact | Implemented + tested with fakes | SV `svc_snapshot_base_runs_start_and_health_only_and_never_changes_zone`, `svc_artifact_build_then_two_independent_instances_boot_from_the_artifact` |
| Build, capture, publish, instantiate | Implemented + tested with fakes | SV `svc_artifact_build_*`, `svc_artifact_capture_publishes_a_ready_instance_and_brings_it_back`, `svc_artifact_build_needs_an_image_base_an_application_and_capture_support` |
| Reuse | Implemented + tested with fakes | SV `svc_a_ready_instance_is_reused_and_a_suspended_one_is_only_reported`, `svc_two_concurrent_deploys_with_reuse_share_one_runtime` |
| Suspend and resume, `stop` mode | Implemented + tested with fakes | SV `svc_a_failed_stop_leaves_the_instance_ready`, `svc_a_resume_that_is_not_healthy_stops_the_server_again` |
| Suspend and resume, `release` mode | Implemented + tested with fakes | SV `svc_end_to_end_release_mode_keeps_only_the_snapshot_and_resumes_from_it`, `svc_a_failure_after_the_release_snapshot_never_loses_the_snapshot`, `svc_a_failed_snapshot_leaves_the_instance_suspended_in_place_with_its_data`, `svc_a_second_release_suspend_keeps_the_earlier_snapshot_until_asked` |
| Destroy keeps persistent data | Implemented + tested with fakes | Same tests; retained snapshots go only with `--delete-retained` |
| Leases and expiry | Implemented + tested with fakes | SV `svc_leases_expire_are_listed_and_can_be_renewed`; SUP `sup_lease_idle_and_max_runtime_suspend_and_unknown_idle_does_not`. An expired lease has an effect only when the supervisor ticks |
| Idle rule | Implemented + tested with fakes | SV `svc_idle_state_needs_no_activity_and_the_probes_agreement`, `svc_guest_operations_resolve_the_instance_and_record_each_use` |
| Concurrency | Implemented + tested with fakes | SV `svc_max_instances_holds_for_two_concurrent_deploys`. One machine; leases across machines rely on expiry |

## Budgets

| Area | Status | Evidence and limits |
|---|---|---|
| Scopes: account, project, agent, service, deployment | Implemented + tested with fakes | B `bud_usage_is_attributed_per_scope_and_window`, `bud_policies_are_stored_per_scope`; SUP `fin_an_agent_facade_attributes_spend_to_its_agent_scope`, `sup_a_project_policy_covers_every_agent` |
| Windows: hour, day, week, month, deployment | Implemented + tested with fakes | B `bud_usage_is_clipped_to_the_window_and_to_the_life_of_the_deployment`, `bud_forecast_projects_each_calendar_window` |
| Per-deployment cap | Implemented + tested with fakes | The service's `max_cost_per_deployment` and the `deployment` window: SV `svc_the_services_own_price_ceilings_gate_candidates` |
| Concurrency caps | Partial | `max_instances`, `max_gpus`, reservations included: B `bud_max_instances_and_max_gpus_are_enforced`, `bud_two_concurrent_requests_cannot_both_take_the_last_room`. GPUs of plain environment deployments are not counted towards `max_gpus` |
| Hardware allow lists and price caps | Implemented + tested with fakes | Domain `budget.rs` unit tests; B `bud_an_unknown_price_fails_closed_under_a_limit_or_a_ceiling` |
| Thresholds | Implemented + tested with fakes | B `bud_every_decision_is_audited_with_its_threshold`; SUP `sup_each_threshold_level_applies_exactly_the_configured_actions` |
| Reservations | Implemented + tested with fakes | B `bud_a_reservation_is_counted_and_expires`; SUP the two crashed-deploy tests above. Only service deploy and resume reserve; other gated operations are authorized without a reservation |
| Three figures | Partial | B `inv_8_reported_comes_from_billing_only_for_project_or_account_and_month`, `inv_8_without_billing_nothing_is_reported`, `bud_suspended_time_is_not_counted_as_compute`, `bud_storage_and_ip_are_estimated_only_with_a_configured_rate`. Gaps: `reported` exists only for project or account and the month; egress and existing snapshot storage are never estimated; volumes and IPs only with configured rates |
| Action `notify` | Implemented + tested with fakes | B `bud_notifications_are_stored_sanitized_and_listed_by_time`; SUP threshold test. Notifications are local documents; nothing is pushed |
| Action `reject_new` | Implemented + tested with fakes | Domain `evaluate`; P `v2_a_budget_refusal_is_a_structured_policy_error_on_both_paths` |
| Action `cheaper_hardware` | Not implemented | Accepted in a policy and reported by the supervisor ("applies when a service is deployed"), but a throttled decision does not change the order of candidates. `service estimate` reports `cheapest_allowed` |
| Action `reduce_concurrency` | Implemented + tested with fakes | SUP `sup_reduce_concurrency_suspends_idle_first_then_least_recently_used` |
| Action `suspend_idle` | Implemented + tested with fakes | SUP `sup_suspend_idle_touches_only_idle_instances_in_the_policy_scope` |
| Actions `stop_running`, `release_runtime` | Implemented + tested with fakes | SUP `sup_hard_stop_suspends_and_never_deletes_and_release_needs_the_policy` |
| Never deleting persistent data | Implemented + tested with fakes | Same test; SUP `fin_the_planner_does_not_propose_destroying_a_suspended_service_runtime` |
| Existing commands gated | Implemented + tested with fakes | SV `fin_the_existing_cost_generating_commands_pass_the_budget_gate`; SUP `fin_storage_is_priced_when_a_rate_is_configured_and_warned_when_not`. The snapshot of a `release` suspend is not gated, by design |
| Delegated operations gated | Implemented + tested with fakes | SUP `gate_a_billable_create_is_refused_over_budget_with_no_upstream_call`, `gate_inv_2_refuses_a_billable_create_while_a_cleanup_is_unresolved`, `gate_cost_raising_updates_pass_the_budget_gate`; D `a_gate_refusal_means_no_upstream_call`. A delegated create in a namespace this client cannot price is "not estimated": allowed with a warning |
| Runtime enforcement | Implemented + tested with fakes | SUP `sup_lease_idle_and_max_runtime_suspend_and_unknown_idle_does_not`, `sup_a_tick_survives_a_failing_action_and_reports_it`, `sup_dry_run_changes_nothing_but_the_status_document`, `sup_two_concurrent_ticks_one_is_busy_and_does_nothing`. Only while a supervisor runs; one profile per supervisor |
| Persistent supervisor | Implemented + tested with fakes | `supervisor run`: SUP `sup_the_loop_ticks_until_cancelled_and_records_who_runs_it`, `sup_status_says_plainly_when_enforcement_is_not_running`. `supervisor install`: CLI `v2_supervisor_install_dry_run_prints_a_unit_and_writes_nothing`, `v2_supervisor_install_is_idempotent_and_keeps_a_differing_unit`. The unit was not started under systemd by any test |
| Audit of decisions | Implemented + tested with fakes | B `bud_without_a_policy_a_request_is_allowed_and_still_audited`, `bud_a_decision_that_cannot_be_audited_is_not_handed_out`; S `audit_is_append_only_newest_first_and_filtered_by_action_prefix` |

## Agent interfaces

| Area | Status | Evidence and limits |
|---|---|---|
| CLI and MCP call the same facade | Implemented + tested with fakes | P `ac_6_*`, `v2_catalog_register_search_get_are_the_same_through_mcp_and_the_facade`, `v2_service_lifecycle_is_the_same_through_mcp_and_the_facade`, `v2_a_budget_refusal_is_a_structured_policy_error_on_both_paths`, `v2_resources_optimization_and_instance_create_reach_the_facade` |
| CLI / MCP parity of the surface | Partial | CLI only: `service tunnel`, `service renew`, `catalog validate`, `catalog import`, `catalog export`, `budget audit`, `supervisor run`, `once`, `install`, `chat`, `agent`, `skills`, `state`, `config validate`. Over MCP `catalog_register` takes manifest text and cannot read files next to a manifest |
| The named MCP tools | Implemented + tested with fakes | The 22 tools of design v2 section 9 exist with strict schemas: P `mcp_02_03_exactly_the_specified_tools_exist_with_strict_schemas` (50 in total with the 6 `inference_*` tools). The mission's own list of 18 names was not available when this row was written; every tool of design section 9 is present |
| Long-running operations | Implemented + tested with fakes | `wait = false`, `get_operation_status`, `cancel_operation`: P `v2_wait_false_returns_accepted_and_the_operation_is_pollable`. Background work lives in the server process: when the server stops, the work is cancelled and compensated, not continued |
| Attribution of calls to an agent | Implemented + tested with fakes | `--as-agent`, `SCALEWAY_CLIENT_AGENT`, MCP client name; SUP `fin_an_agent_facade_attributes_spend_to_its_agent_scope` |

## Agent skills and installers

| Area | Status | Evidence and limits |
|---|---|---|
| Skills | Implemented + tested with fakes | 16 skills; CLI `skill_02_every_skill_has_the_required_sections_and_no_credentials`, `skill_03_skills_install_only_on_request_and_never_overwrite` |
| Claude Code | Implemented + tested with fakes | AG `claude_project_scope_writes_dot_mcp_json`, `claude_user_scope_runs_the_documented_claude_mcp_add`, `claude_user_scope_without_claude_falls_back_to_project_scope_and_says_so`. `~/.claude.json` is never written |
| OpenAI Codex CLI | Implemented + tested with fakes | AG `codex_user_scope_writes_config_toml`, `codex_project_scope_and_codex_home` |
| OpenCode | Implemented + tested with fakes | AG `opencode_user_scope_edits_jsonc_and_keeps_comments`, `opencode_project_scope_and_home_default_and_v1_refusal`. Format from documentation only: OpenCode was not installed on the build machine (`docs/agents.md`) |
| Google Antigravity | Implemented + tested with fakes | AG `antigravity_user_and_project_scope_write_mcp_config_json`, `antigravity_empty_config_file_is_filled_not_refused` |
| Generic | Implemented + tested with fakes | AG `generic_prints_a_snippet_and_copies_skills_only_to_an_explicit_directory` |
| Idempotent, preserves configuration, backups, dry run | Implemented + tested with fakes | AG `skills_selection_force_and_binary_checks`, `status_lists_every_agent_and_scope_and_writes_nothing`, and the per-agent tests above; CLI `v2_install_script_is_posix_idempotent_and_installs_agents_only_on_request` |
| Loading by a real agent | Implemented, see live validation | No automated test starts a real agent against the written configuration |

## Security and reliability

| Area | Status | Evidence and limits |
|---|---|---|
| Secrets by reference, never stored or echoed | Implemented + tested with fakes | SV `inv_5_secret_values_never_reach_documents_operations_audit_or_results`; P `v2_inv_5_secret_env_takes_references_only`; CLI `v2_inv_5_a_literal_secret_on_the_command_line_is_refused_and_not_echoed`; CA `inv_5_a_secret_value_in_a_manifest_is_refused_and_not_echoed` |
| Redaction of guest and upstream output | Partial | G `sec_05_run_output_is_sanitized_and_bounded`, `sec_05_job_logs_are_sanitized_and_a_bad_header_is_an_error`, `inv_5_run_failure_is_redacted_and_the_env_file_is_still_removed`; D `results_are_sanitized_and_bounded`. Best effort: by value only for secrets of 4 characters or more and only in the call that injected them; job logs by pattern only (`docs/security.md`) |
| SSH host identity for run, upload, download, tunnel | Implemented + tested with fakes | `ssh.rs` `host_identity_is_always_verified`, `tunnel_arguments_verify_the_host_and_bind_loopback_only`. Trust on first use without a pinned key |
| Delegation policy, fixed denials, project scoping | Implemented + tested with fakes | D `discover_lists_everything_and_marks_what_policy_denies`, `denied_namespaces_never_reach_the_upstream`, `scope_defaults_are_filled_from_the_profile` |
| Audit log | Partial | Append-only, in backup and export: S `audit_is_append_only_newest_first_and_filtered_by_action_prefix`, `audit_is_part_of_backup_export_and_import`; D `the_gate_authorizes_before_and_records_after_every_mutation`. Not audited: delegated calls refused by policy before the ownership check, and delegated reads. No tamper protection beyond file permissions |
| Storage migration keeps data | Implemented + tested with fakes | S `cat_04_a_version_1_database_migrates_to_version_2_with_its_data`, `migrations_apply_once_and_files_are_private` |
| Locks and leases | Implemented + tested with fakes | S `leases_exclude_other_processes`, `a_dead_local_holder_is_recovered_and_flags_reconciliation`; B, SV, SUP concurrency tests named above |
| Read-only commands never mutate | Implemented + tested with fakes | CLI `v2_read_only_service_budget_supervisor_and_resource_commands_never_mutate` |
| Unsupported features fail explicitly | Implemented + tested with fakes | A `inv_9_a_gated_or_unhealthy_recipe_never_yields_an_installed_application`; D `list_refuses_an_ambiguous_or_substituted_kind` |
| Network policy for guests | Not implemented | Guests get a public IP; security groups are not managed by the typed lifecycle |

## Testing

| Area | Status | Evidence and limits |
|---|---|---|
| All automated tests use fakes (QA-03) | Implemented + tested with fakes | Fake cloud, fake upstream MCP server, mock guests (`crates/test-support`). No test opens a network connection beyond loopback |
| Unit and integration tests for version 2 | Implemented + tested with fakes | New integration suites: SV, B, SUP, CA, D, G, A, AG, and the `v2_*` tests of P and CLI. Domain unit tests in `catalog.rs`, `budget.rs`, `service.rs` |
| CLI through the real binary | Implemented + tested with fakes | CLI `v2_help_of_every_new_command_group_renders`, `v2_argument_errors_exit_2_and_are_json_under_json` |
| Dependency rule | Implemented + tested with fakes | `crates/cli/tests/dependency_rule.rs` |
| Release gates | — (not restated here) | The four gates of spec 10.3. Their output for this build belongs to the final report and `docs/progress.md` |
| Live validation | Implemented, see live validation | `docs/live-validation.md`. Nothing in this file is a live result |
| Platforms | Partial | Linux only was built and tested (QA-02) |

## Partial and not implemented, in one list

1. Instance restart (reboot) and modify: delegation only, no typed operation.
2. Volumes: create, resize and free-standing attach or detach by delegation only; multi-volume capture refused.
3. Images: no typed command; listing by delegation.
4. IPs: typed only inside the lifecycle.
5. Private networks, security groups, SSH keys: delegation only; no native typed commands.
6. Delegated calls: no journal, no compensation, no dependency tracking.
7. Capacity discovery: availability per type and zone only, when product metadata exposes it.
8. Quota discovery: not implemented.
9. Dependency tracking: none for resources created through delegation.
10. Inference snap recipe: `engine`, `model`, `auth_proxy`, non-loopback host gated.
11. Anbox recipe: node preparation, capture and restore gated.
12. Tunnels: CLI only.
13. Chat with a service instance: not integrated; chat does not record a use.
14. Artifacts in the catalog: read-only; not part of register, import, export, remove.
15. Budget concurrency: GPUs of plain environment deployments are not counted.
16. Three figures: `reported` only for project or account and the month; egress and existing snapshot storage never estimated; volumes and IPs only with configured rates.
17. Budget action `cheaper_hardware`: not implemented (accepted, reported, no effect).
18. CLI / MCP parity: the CLI-only commands listed above.
19. Redaction: best effort; job logs by pattern only.
20. Audit: policy denials and delegated reads are not recorded; no tamper protection.
21. Network policy for guests: not implemented.
22. Platforms: Linux only.
23. Crash recovery limits: service recovery needs a supervisor tick; an instance left in `resuming` can only be destroyed.
