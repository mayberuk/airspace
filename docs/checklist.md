# Checklist

This maps each design rule and each carried feature to the module that implements it and the named
test that checks it. Paths are relative to the repository root. Test names are the function names
in the file shown.

Status values:
- **met**: a named test checks the behaviour.
- **partial**: the behaviour exists but a part of it has no named test.
- **by design**: nothing in the code can violate it, so no test checks it.
- **deferred**: not built yet, with the reason. Listed under Open decisions below.

## Design rules

### 1. Measure, never sum reservations
CPU capacity comes from measured idle threads, never from a sum of reservations or pinned lists.
Module: `crates/airspace-sched/src/cpu.rs`, with admission in `crates/airspace-engine`.

| Test | File |
|---|---|
| `waits_with_cpu_when_idle_is_half_a_thread_short_of_the_minimum` | `crates/airspace-sched/tests/cpu.rs` |
| `a_cpu_reported_over_fully_busy_counts_as_no_idle_rather_than_negative` | `crates/airspace-sched/tests/cpu.rs` |
| `a_job_is_charged_for_the_use_it_has_not_shown_until_its_charge_fades` | `crates/airspace-sched/tests/cpu.rs` |
| `measured_idle_starts_exact_fit_and_refuses_one_past` | `crates/airspace-engine/tests/sim_admission.rs` |
| `seeded_idle_invariant_after_profile_holds_and_limits` | `crates/airspace-engine/tests/sim_admission.rs` |

Status: **met**. `keep_cpus` is an affinity set from the active profile, not a reservation. It is
tested by `kept_cpus_leave_idle_and_come_back_as_the_affinity` in `crates/airspace-sched/tests/profiles.rs`.

### 2. No global gate lock; admit by resource fit
Two gates whose resources do not overlap both start, and a gate does not wait for another gate's
lock.
Module: `crates/airspace-sched/src/queue.rs`, `crates/airspace-sched/src/resources.rs`.

| Test | File |
|---|---|
| `two_gates_with_disjoint_resources_both_start` | `crates/airspace-sched/tests/resources.rs` |
| `round_robin_interleaves_two_gates_by_shard` | `crates/airspace-sched/tests/queue.rs` |
| `a_capacity_one_resource_serializes_its_holders_and_names_the_holder` | `crates/airspace-sched/tests/resources.rs` |

Status: **met**. The only lock in the code is `engine.lock` in `crates/airspace-store/src/ledger.rs`,
which keeps a second daemon off one state directory. It is a process lock, not a gate lock.

### 3. Stop only on real pressure; only re-runnable shards; cheapest first; agents never
Module: `crates/airspace-memory/src/pressure.rs`, `crates/airspace-engine/src/enforce.rs`.

| Test | File |
|---|---|
| `full_meeting_urgent_full_moves_to_stopping` | `crates/airspace-memory/tests/pressure.rs` |
| `some_at_stop_some_for_stop_windows_with_scarce_memory_stops` | `crates/airspace-memory/tests/pressure.rs` |
| `victim_is_the_cheapest_rerunnable_preemptible_job_holding_memory` | `crates/airspace-memory/tests/pressure.rs` |
| `never_picks_a_job_that_is_not_preemptible_or_not_rerunnable` | `crates/airspace-memory/tests/pressure.rs` |
| `enforce_stops_cheapest_owned_job_then_kills_after_grace` | `crates/airspace-engine/tests/sim_pressure.rs` |
| `reused_session_is_never_signalled` | `crates/airspace-engine/tests/sim_pressure.rs` |
| `cgroup_pressure_kills_one_rerunnable_shard_and_requeues_it` | `crates/airspace-engine/tests/sim_pressure.rs` |
| `a_shard_stopped_for_pressure_is_requeued_up_to_max_requeues` | `crates/airspace-gate/tests/run.rs` |

Status: **partial**. "Agents never" holds by construction: an agent session is not an airspace job,
so the scheduler has no handle to it. No test asserts that directly; the filter above is what is
tested. Pressure stops act only in `enforce` mode. In `hold` mode, the default, new starts wait and
nothing running is signalled. In `shadow` mode the engine records the decision
and signals nothing, tested by `shadow_records_memory_wait_pause_and_stop_but_starts_and_never_signals`
in `crates/airspace-engine/tests/sim_pressure.rs`. See the deferred list below.

### 4. One lifecycle owner; "preempted" for other clients
The engine owns each request's state. A `run` job stopped for pressure reports `preempted`, exit 76,
and its caller is told so. Module: `crates/airspace-engine/src/engine.rs`, with the exit mapping in
`crates/aspc/src/main.rs` and `crates/airspace-proto/src/exit.rs`.

| Test | File |
|---|---|
| `enforce_stops_cheapest_owned_job_then_kills_after_grace` (asserts `Preempted`, 76) | `crates/airspace-engine/tests/sim_pressure.rs` |
| `run_outcomes_map_to_airspace_codes` (includes `preempted` → 76) | `crates/aspc/tests/cli_cmd.rs` |
| `exit_codes_match_the_contract` | `crates/airspace-proto/tests/protocol.rs` |
| `live_job_is_adopted_and_real_exit_is_delivered_once` | `crates/airspace-engine/tests/sim_restart.rs` |

Status: **partial**. The single-owner property is by design (the engine holds the only job table).
The tests above check outcomes and exit codes, not the absence of a second owner.

### 5. Learn memory per workload class; measure at exit; backfill with an age limit
Module: `crates/airspace-store/src/estimates.rs`, `crates/airspace-memory/src/estimate.rs`,
`crates/airspace-sched/src/queue.rs`.

| Test | File |
|---|---|
| `newest_peaks_are_bounded_independently_by_class_and_fingerprint` | `crates/airspace-store/tests/estimates.rs` |
| `tail_is_the_ninety_fifth_percentile_with_percent_margin` | `crates/airspace-memory/tests/estimate.rs` |
| `forty_runs_use_the_tail_with_the_minimum_margin` | `crates/airspace-memory/tests/estimate.rs` |
| `exit_learns_short_job_memory_and_gate_unit_duration` | `crates/airspace-engine/tests/sim_gate.rs` |
| `small_jobs_backfill_past_a_blocked_large_one_until_its_age_limit` | `crates/airspace-sched/tests/queue.rs` |
| `age_limit_reserves_idle_threads_for_the_oldest_fittable_request` | `crates/airspace-engine/tests/sim_gate.rs` |

Status: **met**.

### 6. Record every wait; append-only; survives restarts
Module: `crates/airspace-store/src/ledger.rs`, `crates/airspace-store/src/history.rs`.

| Test | File |
|---|---|
| `reopen_preserves_order_and_duplicates` | `crates/airspace-store/tests/ledger.rs` |
| `rotation_preserves_each_archive_and_reopens_with_only_live_records` | `crates/airspace-store/tests/ledger.rs` |
| `torn_only_file_is_cut_but_committed_corruption_is_preserved` | `crates/airspace-store/tests/ledger.rs` |
| `a_death_at_any_step_of_a_compaction_loses_no_live_record` | `crates/airspace-store/tests/ledger.rs` |
| `a_full_disk_leaves_the_ledger_as_it_was_and_open_for_appends` | `crates/airspace-store/tests/ledger.rs` |
| `the_newest_eight_archives_are_kept_and_files_of_other_names_are_not_touched` | `crates/airspace-store/tests/ledger.rs` |
| `every_kind_of_record_has_its_place_in_a_compaction` | `crates/airspace-engine/tests/compaction.rs` |
| `a_full_disk_is_reported_once_until_a_compaction_works_and_work_goes_on` | `crates/airspace-engine/tests/compaction.rs` |
| `a_gate_in_several_files_counts_once_with_the_steps_that_one_of_them_kept` | `crates/airspace-store/tests/history.rs` |
| `wait_leave_admit_and_measurements_survive_reopen` | `crates/airspace-engine/tests/sim_admission.rs` |
| `seven_days_roll_up_waits_gate_results_and_memory_decisions` | `crates/airspace-store/tests/history.rs` |

Status: **met**.

### 7. Restart-safe; re-adopt running work; version skew
Module: `crates/airspace-engine/src/reconcile.rs`,
`crates/airspace-host/src/procfs.rs`, `crates/airspace-provision/src/pool.rs`,
`crates/airspace-server/src/conn.rs`, `crates/airspace-engine/src/inputs.rs`,
`crates/aspc/src/upgrade/mod.rs`.

| Test | File |
|---|---|
| `live_job_is_adopted_and_real_exit_is_delivered_once` | `crates/airspace-engine/tests/sim_restart.rs` |
| `foreign_boot_or_recycled_token_reports_lost_and_never_signals` | `crates/airspace-engine/tests/sim_restart.rs` |
| `reconcile_releases_admission_after_thirty_seconds` | `crates/airspace-engine/tests/sim_restart.rs` |
| `a_shard_whose_shim_is_gone_runs_on_until_its_group_is_empty_and_is_then_started_again` | `crates/airspace-engine/tests/sim_lost_shim.rs` |
| `a_rerunnable_shard_without_a_group_is_not_started_again_after_its_shim_is_lost` | `crates/airspace-engine/tests/sim_lost_shim.rs` |
| `a_lost_run_ends_with_an_unknown_exit_code_and_is_not_repeated` | `crates/airspace-engine/tests/sim_lost_shim.rs` |
| `reconcile_keeps_instances_of_readopted_jobs` | `crates/airspace-engine/tests/sim_adopt.rs` |
| `a_lease_adopted_after_restart_survives_orphan_cleanup_and_is_torn_down_on_release` | `crates/airspace-provision/tests/pool.rs` |
| `start_token_is_field_22_with_the_trimmed_boot_id` | `crates/airspace-host/tests/procfs_parse.rs` |
| `hello_outside_the_protocol_range_gets_version_skew_and_a_close` | `crates/airspace-server/tests/server.rs` |
| `version_skew_error_exits_78` | `crates/aspc/tests/cli_cmd.rs` |
| `hello_range_excluding_the_client_exits_78` | `crates/aspc/tests/cli_cmd.rs` |
| `competing_process_gets_engine_busy_and_release_allows_reacquisition` | `crates/airspace-store/tests/ledger.rs` |
| `a_restart_after_any_row_changes_neither_what_runs_nor_how_it_ends` | `crates/airspace-engine/tests/sim_resume.rs` |
| `inputs_that_do_not_match_are_released_and_the_request_says_which_check_failed` | `crates/airspace-engine/tests/sim_resume.rs` |
| `a_request_whose_entry_is_missing_ends_with_the_missing_environment_error` | `crates/airspace-engine/tests/sim_resume.rs` |
| `a_request_whose_client_does_not_come_back_is_cancelled` | `crates/airspace-engine/tests/sim_resume.rs` |
| `status_and_doctor_say_whether_queued_work_survives_a_restart` | `crates/airspace-engine/tests/sim_inputs.rs` |
| `a_failure_at_any_step_of_a_launch_never_runs_the_command_twice` | `crates/airspace-engine/tests/held_launch.rs` |
| `a_queued_run_and_gate_finish_for_their_clients_after_the_daemon_is_killed` | `crates/airspaced/tests/queued_inputs.rs` |
| `a_reopened_daemon_goes_on_as_it_would_have_without_a_compaction_and_wherever_one_died` | `crates/airspace-engine/tests/compaction.rs` |
| `a_token_starts_no_second_job_until_thirty_days_after_the_end` | `crates/airspace-engine/tests/compaction.rs` |
| `a_daemon_that_keeps_crashing_at_its_start_rewrites_nothing` | `crates/airspace-engine/tests/compaction.rs` |
| `a_running_gate_shard_survives_sigkill_and_restart_with_its_pid_and_exit_code` | `crates/airspaced/tests/restart.rs` |
| `a_switch_keeps_a_run_a_gate_shard_and_a_queued_run_with_their_output_and_codes` | `crates/airspaced/tests/upgrade.rs` |

Status: **met**.

### 8. Waiting lives in the scheduler; re-attachable by id; fail fast with 75 and 76
Module: `crates/airspace-server/src/dispatch.rs`, `crates/aspc/src/client.rs`,
`crates/airspace-engine/src/requests.rs`.

| Test | File |
|---|---|
| `a_client_that_disconnects_and_attaches_within_client_grace_resumes_the_stream` | `crates/airspace-server/tests/server.rs` |
| `a_disconnected_request_is_cancelled_after_client_grace_or_its_own_rejoin_time` | `crates/airspace-server/tests/server.rs` |
| `fail_fast_run_that_cannot_start_answers_queued_and_closes` | `crates/airspace-server/tests/server.rs` |
| `fail_fast_ready_attach_and_expiry` | `crates/airspace-engine/tests/sim_admission.rs` |
| `waiting_disconnect_expires_at_grace_boundary` | `crates/airspace-engine/tests/sim_admission.rs` |
| `fail_fast_gate_that_cannot_start_exits_75_with_its_id` | `crates/aspc/tests/cli_local.rs` |
| `gate_reattaches_when_the_daemon_drops_mid_request` | `crates/aspc/tests/cli_cmd.rs` |
| `attach_to_a_run_hands_over_stdio` | `crates/aspc/tests/cli_cmd.rs` |
| `a_rejoin_keeps_printing_while_the_daemon_is_down_and_continues_at_the_next_byte` | `crates/aspc/tests/follow.rs` |
| `a_daemon_that_stays_away_past_the_rejoin_time_exits_72_with_the_token` | `crates/aspc/tests/follow.rs` |
| `a_waiting_run_is_cancelled_once_its_rejoin_time_is_over` | `crates/airspace-server/tests/follow.rs` |

Status: **met**.

### 9. Unprivileged by default; cgroup enforcement is an upgrade
Module: `crates/airspace-host/src/cgroup.rs`, `crates/airspace-engine/src/enforce.rs`,
`crates/airspace-server/src/listen.rs`.

| Test | File |
|---|---|
| `absent_controller_and_disabled_child_creation_each_prevent_prepare` | `crates/airspace-engine/tests/sim_restart.rs` |
| `delegated_controllers_create_leaf_without_memory_limits_in_shadow` | `crates/airspace-engine/tests/sim_restart.rs` |
| `support_without_memory_and_pids_is_not_enforceable` | `crates/airspace-host/tests/cgroupfs.rs` |
| `a_leaf_or_request_linked_outside_the_holder_is_refused_by_every_operation` | `crates/airspace-host/tests/cgroupfs.rs` |
| `a_name_that_is_not_a_leaf_is_refused_by_every_operation` | `crates/airspace-host/tests/cgroupfs.rs` |
| `a_readopted_advisory_setup_does_not_delay_enforcement` | `crates/airspace-engine/tests/sim_adopt.rs` |
| `enforcement_starts_when_the_conflicting_socket_closes_beside_a_running_advisory_job` | `crates/airspace-engine/tests/real_advisory.rs` |
| `start_makes_the_directory_private_and_the_socket_owner_only` | `crates/airspace-server/tests/server.rs` |
| `a_peer_with_another_uid_gets_forbidden_and_a_close` | `crates/airspace-server/tests/server.rs` |
| `signalling_a_session_with_no_job_group_signals_nothing` | `crates/airspace-host/tests/spawn_real.rs` |

Status: **met**.

### 10. Host behind interfaces; deterministic simulation
Module: `crates/airspace-host/src/lib.rs` (host interfaces), `crates/airspace-host/src/fake.rs`
(fake host), the simulation harness `crates/airspace-engine/tests/sim_support.rs`.

| Test | File |
|---|---|
| `profile_duration_expires_exactly_and_replays` | `crates/airspace-engine/tests/sim_controls.rs` |
| `seeded_idle_invariant_after_profile_holds_and_limits` | `crates/airspace-engine/tests/sim_admission.rs` |
| `shadow_records_memory_wait_pause_and_stop_but_starts_and_never_signals` | `crates/airspace-engine/tests/sim_pressure.rs` |
| `real_advisory_runs_two_steps_and_preserves_both_logs` | `crates/airspace-engine/tests/real_advisory.rs` (real processes, for contrast) |

Status: **met**.

### 11. Single host first; no fleet, automatic modes, game detection, agreements or boosts
Checked by searching `crates/` for `fleet`, `offload`, `boost`, `agreement`, `game`, and idle-detection
terms outside test directories. The search returned no matches.

Status: **by design**. No test asserts the absence. See Open decisions below.

## Carried features

| Feature | Module | Named test | Status |
|---|---|---|---|
| Ordered queue | `crates/airspace-sched/src/queue.rs` | `threads_granted_earlier_in_a_plan_leave_later_entries_waiting_at_their_position` (`crates/airspace-sched/tests/cpu.rs`); `a_removed_job_leaves_the_queue_and_later_entries_move_up` (`crates/airspace-sched/tests/queue.rs`) | met |
| Runtime guard | `crates/airspace-gate/src/run.rs`, `crates/airspace-gate/src/guard.rs`, `crates/airspace-engine/src/reconcile.rs` | `one_bad_unit_in_454_is_named_within_the_default_budget`; `each_mode_excuses_only_what_it_may` (`crates/airspace-gate/tests/guard.rs`); `work_of_another_request_counts_whichever_of_the_two_started_first` (`crates/airspace-engine/tests/guard_overlap.rs`); `a_restart_at_any_step_of_a_split_goes_on_with_the_same_parts_to_the_same_result` (`crates/airspace-engine/tests/guard_replay.rs`); `guard_report_is_the_default_and_lists_proposals_without_writing` (`crates/aspc/tests/cli_local.rs`) | met |
| Learned peaks | `crates/airspace-memory/src/estimate.rs` | `tail_is_the_ninety_fifth_percentile_with_percent_margin` | met |
| Durable ledger and reconcile | `crates/airspace-store/src/ledger.rs`, `crates/airspace-engine/src/reconcile.rs` | `reopen_preserves_order_and_duplicates`; `a_death_at_any_step_of_a_compaction_loses_no_live_record`; `reconcile_releases_admission_after_thirty_seconds` | met |
| Process identity by start token | `crates/airspace-host/src/procfs.rs` | `foreign_boot_or_recycled_token_reports_lost_and_never_signals` | met |
| Hard memory ceiling with systemd-oomd, for jobs | `crates/airspace-host/src/cgroup.rs` (writes `memory.max` for a run with `--memory`, for a job that states no size, and for every job in enforce mode, from `crates/airspace-engine/src/exec.rs`) | `a_leaf_with_memory_limits_also_gets_max_swap_max_and_oom_group` (`crates/airspace-host/tests/cgroupfs.rs`); `model_cap_decision_is_enforced_in_enforce_mode` (`crates/airspace-memory/tests/caps.rs`) | **deferred**: see below |
| Agents never stopped | by construction (see rule 3) | none | by design |
| CPU-history sampler | `crates/airspace-engine/src/sampler.rs` (`record_utilisation` writes `utilisation.jsonl`, log opened in `engine.rs`); `crates/airspace-store/src/history.rs` (reads it) | `seven_days_roll_up_utc_thread_use_and_hold_windows` covers the read side | **partial**: no test checks the write cadence |
| Status and queue commands | `crates/airspace-engine/src/views.rs`, `crates/aspc/src/render.rs` | `status_json_prints_each_running_argv_as_the_daemon_sent_it` (`crates/aspc/tests/cli_cmd.rs`); `queue_and_why_answer_from_the_in_process_engine` (`crates/aspc/tests/cli_local.rs`); `status_and_queue_answer_their_documents_with_the_queued_request` (`crates/airspace-server/tests/server.rs`) | met |
| Auto-routing hook | `crates/aspc/src/hook.rs` | `rewrites_cargo_test_inside_a_cd_chain`; `keeps_pipes_and_routes_only_the_heavy_side`; `arbitrary_commands_never_fail_the_hook` (`crates/aspc/tests/hook.rs`); nine unit tests in `crates/aspc/src/hook.rs` | met |
| Doctor checks | `crates/aspc/src/render.rs`, `crates/airspace-engine/src/views.rs` | `doctor_without_a_daemon_fails_the_socket_check` (`crates/aspc/tests/cli_local.rs`); `status_and_doctor_say_whether_queued_work_survives_a_restart` (`crates/airspace-engine/tests/sim_inputs.rs`); `systemd_must_be_254_or_newer`, `lingering_is_reported_and_never_fails_doctor`, `stored_environment_values_are_counted_and_never_shown` and `quarantined_logs_are_named_beside_stored_values_and_kept` (`crates/aspc/tests/doctor.rs`) | **partial**: see below |
| Removal of environment values that older versions stored | `crates/airspace-store/src/ledger.rs`, `crates/aspc/src/local.rs` | `every_ledger_file_is_cleared_and_nothing_else_is_touched`; `a_frame_that_does_not_decode_leaves_its_file_alone_and_names_it` (`crates/airspace-store/tests/scrub.rs`); `purge_without_yes_or_a_terminal_changes_nothing`; `purge_asks_on_a_terminal_and_acts_only_on_yes`; `purge_refuses_while_the_state_folder_is_owned` (`crates/aspc/tests/doctor.rs`) | met |
| Routed commands: `extra` and `skip` | `crates/aspc/src/hook.rs` | `route_config_disables_or_replaces_the_heavy_list`; `the_hook_adds_route_extra_and_lets_skip_win_over_every_list` (`crates/aspc/tests/hook.rs`) | met |
| Dashboard `hosts` | `crates/airspaced/src/main.rs`, `crates/airspace-web` | `hosts_from_machine_toml_reach_the_dashboard`; `any_hosts_entry_that_is_not_a_host_stops_the_daemon_from_starting` (`crates/airspaced/tests/dashboard.rs`) | met |
| Log cap and its notice | `crates/airspace-host/src/output_log.rs` | `a_job_past_its_log_cap_keeps_its_exit_code_and_the_client_is_told`; `shards_and_teardown_hooks_use_the_configured_merged_log` (`crates/airspaced/tests/log_cap.rs`) | met |
| Upgrade names what holds it back | `crates/aspc/src/upgrade/mod.rs` | `what_holds_a_switch_back_is_named_up_to_three_of_each_kind` (`crates/aspc/src/upgrade/mod.rs`) | met |
| Closing line of `run` and `attach` | `crates/aspc/src/main.rs` | `the_last_line_on_stderr_says_how_a_run_or_attach_ended` (`crates/aspc/tests/follow.rs`) | met |
| `why` by pages | `crates/airspace-engine/src/views.rs`, `crates/aspc/src/render.rs` | `why_pages_follow_one_another_and_carry_the_finish_once` (`crates/airspace-engine/tests/sim_why.rs`); `a_wait_history_over_one_frame_is_refused_whole_and_read_in_pages` (`crates/airspace-server/tests/server.rs`); `why_joins_the_pages_of_a_daemon_that_has_them_and_prints_what_one_reply_would` (`crates/aspc/tests/views.rs`) | met |
| Refused callers exit 77 | `crates/airspace-proto/src/exit.rs` | `exit_codes_match_the_contract` (`crates/airspace-proto/tests/protocol.rs`); `a_refused_control_command_exits_77` (`crates/aspc/tests/control_cmd.rs`) | met |
| Dismissed proposals stay dismissed | `crates/airspace-engine/src/control.rs` | `a_report_proposal_stays_dismissed_after_a_restart`; `a_write_proposal_dismissed_after_its_client_was_cut_off_is_not_written_on_attach` (`crates/airspaced/tests/dismissed_proposal.rs`) | met |
| Private socket, JSON lines | `crates/airspace-proto/src/framing.rs`, `crates/airspace-server/src/listen.rs` | `framing_bounds_each_line_and_preserves_the_next_message`; `framing_rejects_truncation_bad_utf8_and_non_objects`; `start_makes_the_directory_private_and_the_socket_owner_only` | met |
| Profiles | `crates/airspace-sched/src/profiles.rs`, `crates/airspace-model/src/config.rs` | `hold_all_holds_every_new_start`; `a_profile_without_kept_cpus_pins_nothing` (`crates/airspace-sched/tests/profiles.rs`); `use_until_an_rfc3339_time_ends_at_that_instant` (`crates/aspc/tests/profile_cmd.rs`) | met |
| Bootstrap install script (the shell test is one list of cases; the functions named check them) | `packaging/bootstrap.sh`, `packaging/make-bootstrap.sh` | `run_install`; `no_setup` (`packaging/tests/bootstrap.sh`) | met |
| Setup | `crates/aspc/src/setup/` | `a_clean_machine_gets_every_check_and_step`; `without_a_terminal_the_plan_is_shown_and_the_exit_is_64`; `a_terminal_asks_each_question_in_order_and_plans_the_answers`; `anything_but_yes_at_the_end_changes_nothing`; `without_a_fence_the_new_version_only_waits_beside_the_running_one` (`crates/aspc/tests/setup.rs`) | met |
| MCP server, read tools | `crates/aspc/src/mcp/` | `modern_discover_lists_schema_and_calls_status`; `legacy_initializes_and_uses_old_result_shapes` (`crates/aspc/tests/mcp.rs`) | met |
| MCP server, submitting tools | `crates/aspc/src/mcp/submit.rs` | `without_the_flag_no_submitting_tool_is_listed_or_answers`; `with_the_flag_the_submitting_tools_follow_the_reading_ones_and_say_what_they_do`; `a_folder_outside_the_root_is_refused`; `killing_the_server_keeps_a_running_and_a_queued_job_for_the_next_one` (`crates/aspc/tests/mcp_submit.rs`) | met |
| Agent connections | `crates/aspc/src/setup/agents.rs` | `each_found_agent_is_connected_as_answered_and_only_after_the_last_yes`; `yes_connects_no_agent_and_prints_how_to`; `another_codex_entry_is_left_and_the_replacing_command_is_printed`; `an_existing_cursor_file_is_never_written` (`crates/aspc/tests/setup_agents.rs`) | met |
| Uninstall | `packaging/uninstall.sh` | `removes_owner`; `expect_uninstalled` (`packaging/tests/install-dry-run.sh`) | met |

## Doctor rows and the purge check

`aspc doctor` adds these rows from the client's own machine and state folder:

| Row | Fails when | What it says |
| --- | --- | --- |
| `systemd` | `systemctl --user --version` reports less than 254, or is not found | systemd 254 or newer is needed to keep jobs over a restart |
| `lingering` | never | when off, the command that turns it on: `loginctl enable-linger` |
| `stored environments` | a ledger file holds environment values or cannot be read, or `legacy-quarantine/` holds logs of old setup hooks or cannot be read | the number of records and files and the removal command, or the file's name; for logs, the folder and the removal command; never a value |

To check the purge, stop the daemon and run `aspc state purge-legacy`. On a terminal it asks first;
without a terminal it exits 64 unless `--yes` is given; while a daemon owns the state folder it exits
69. It deletes the quarantined logs and clears the values in `ledger.jsonl`, `ledger.jsonl.1` and
`ledger.*.jsonl`. A file with a frame that does not decode stays as it is and is named. A torn last
line is kept as it is. After a successful run, the `stored environments` row reads `none`.

## Adoption and wire tests

1. `reconcile_keeps_instances_of_readopted_jobs`, in `crates/airspace-engine/tests/sim_adopt.rs`,
   covers that reconcile registers the instances of re-adopted jobs.
2. `gate_result_converts_to_the_wire_type`, in `crates/airspace-engine/tests/gate_wire.rs`, covers
   that the engine builds the wire `GateResult` through one conversion, so `airspace-gate`'s own
   result types do not leak onto the wire.

`a_lease_adopted_after_restart_survives_orphan_cleanup_and_is_torn_down_on_release` and
`adopting_an_already_known_instance_keeps_its_original_lease`, in
`crates/airspace-provision/tests/pool.rs`, cover that a pool adopts a recorded instance together
with its setup environment and keeps the lease of one it already knows.

## Open decisions

Unmet: items the code does not meet, or meets only in part, for a decision.

1. **Deferred: hard per-job memory ceiling with systemd-oomd.** The cgroup `memory.max` cap is
   written for a `run` with `--memory`, for a stated limit, for a job that states no size (`memory.unstated_ceiling`), and for
   every job when `memory.mode = "enforce"`
   (`crates/airspace-engine/src/exec.rs`; `crates/airspace-engine/tests/sim_limits.rs`). Neither unit file
   sets a `ManagedOOM*` option; `packaging/tests/install-dry-run.sh` checks their text. `aspc doctor`
   has a `systemd-oomd` row (`crates/aspc/src/render.rs`). Proposed: waive until memory
   enforcement is switched on.
2. **Deferred: pressure stops act only in enforce mode.** In hold mode, the default, the engine
   holds new starts and stops nothing. In shadow mode it records would-be pauses and stops in
   `decisions.jsonl` and starts shards anyway. Proposed: defer with item 1.
3. **Waive: rule 11 met by absence.** The search found nothing, but no test asserts the absence.
   Proposed: waive.
4. **Partial coverage, no code change proposed:** the doctor checks other than `socket`,
   `queued_survives_restart`, `systemd`, `lingering` and `stored environments` have no named test; the utilisation sampler's write cadence has no test; "agents never stopped" and "one
   lifecycle owner" hold by construction, with no test that asserts them.
