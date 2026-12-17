#!/usr/bin/env bash
# Print a cargo-nextest -E expression.
#   ci-relay-filter.sh 0|1|2|3   locked relay tests for that shard
#   ci-relay-filter.sh rest      every test except those shards
#
# Shard weights are the run 49844280874 durations minus the 10s source gap
# each locked test used to wait out. See tests/common/mod.rs stop_bot.
# The relay integration tests live in fanout, reconnect, ingest, and destinations.
set -euo pipefail

# ~88s, plus the idle-publisher and pending-accept waits
shard0=(
  dashboard_backoff_when_a_sink_dies_then_live_again
  dashboard_relays_three_destinations_added_over_http
  relays_ffmpeg_publish_to_a_local_sink
  dashboard_never_exposes_stream_keys
  dashboard_rejects_foreign_host_and_requires_token_on_writes
  a_silent_publisher_releases_the_claim_and_the_next_publish_goes_live
  pending_accepts_are_capped_and_idle_ones_close
)
# ~91s, plus the keyframe-wait recovery
shard1=(
  disabling_one_saved_destination_stops_only_that_output
  a_paused_reader_resumes_on_a_keyframe_without_reconnect
  relays_ffmpeg_publish_to_three_sinks
  a_missing_name_is_reported_without_waiting_for_a_keyframe
  a_source_without_a_keyframe_errors_then_recovers
  sigterm_stops_relays_and_frees_the_port
)
# ~92s, plus the silent TLS handshake
shard2=(
  dashboard_toggle_disables_one_destination
  reconnects_a_killed_sink_without_stalling_the_others
  relays_ffmpeg_over_rtmps_and_a_bad_cert_is_a_destination_error
  a_fast_publisher_is_forwarded_without_wall_clock_pacing
  a_silent_tls_handshake_errors_and_the_other_destination_stays_live
  stored_and_cli_destinations_keep_separate_status_rows
  a_panicked_destination_retries_and_the_other_stays_playable
)
# ~100s, plus the write-stall deadline
shard3=(
  dashboard_stop_drops_destinations_and_keeps_ingest
  a_blackhole_hits_backoff_at_the_connect_timeout
  persisted_destination_relays_after_restart
  a_cli_destination_reports_a_nonzero_bitrate
  cli_dest_key_from_the_environment_is_not_in_argv
  stream_keys_never_appear_in_trace_logs
  five_source_restarts_keep_monotonic_timestamps
  a_sink_that_stops_reading_hits_the_write_deadline
)

term() {
  printf 'test(/^%s$/)' "$1"
}

union() {
  local expr="" name piece
  for name in "$@"; do
    piece="$(term "$name")"
    if [[ -z "$expr" ]]; then
      expr="$piece"
    else
      expr="$expr + $piece"
    fi
  done
  printf '%s' "$expr"
}

mode="${1:?usage: ci-relay-filter.sh 0|1|2|3|rest}"
case "$mode" in
  0) names=("${shard0[@]}") ;;
  1) names=("${shard1[@]}") ;;
  2) names=("${shard2[@]}") ;;
  3) names=("${shard3[@]}") ;;
  rest)
    all=("${shard0[@]}" "${shard1[@]}" "${shard2[@]}" "${shard3[@]}")
    printf 'all() - (binary(/^(fanout|reconnect|ingest|destinations)$/) & (%s))\n' "$(union "${all[@]}")"
    exit 0
    ;;
  *)
    echo "unknown shard: $mode" >&2
    exit 2
    ;;
esac

printf 'binary(/^(fanout|reconnect|ingest|destinations)$/) & (%s)\n' "$(union "${names[@]}")"
