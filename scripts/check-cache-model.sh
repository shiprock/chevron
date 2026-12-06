#!/usr/bin/env bash
# Run the daemon models without writing TLC artifacts into the repo.
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 || ! -f "$1" || ($# -eq 2 && "$2" != --counterexamples) ]]; then
    echo "Usage: bash scripts/check-cache-model.sh /path/to/tla2tools.jar [--counterexamples]" >&2
    exit 2
fi

jar="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
run_dir="$(mktemp -d "${TMPDIR:-/tmp}/chevron-cache-model.XXXXXX")"
cp "$root/tests/cache-model/"*.tla "$root/tests/cache-model/"*.cfg "$run_dir"

check() {
    java -Xmx1024m -XX:+UseParallelGC -cp "$jar" tlc2.TLC \
        -workers 2 -config "$2.cfg" "$1.tla"
}

counterexample() {
    local model="$1" constant="$2" kind="$3" property="$4" result=0
    local variant="$model-$constant-$property"
    local message="Error: Invariant $property is violated." expected=12
    if [[ "$kind" == PROPERTY ]]; then
        message="Error: Temporal property $property was violated."
        expected=13
    fi
    awk -v constant="$constant" '
        /^INVARIANTS?([[:space:]]|$)|^PROPERT(Y|IES)([[:space:]]|$)/ { exit }
        $1 == constant && $2 == "=" { $3 = "FALSE" }
        $1 == "CONSTANT" && $2 == constant && $3 == "=" { $4 = "FALSE" }
        { print }
    ' "$model.cfg" > "$variant.cfg" || return
    printf '\n%s %s\n' "$kind" "$property" >> "$variant.cfg" || return
    check "$model" "$variant" > "$variant.log" 2>&1 || result=$?
    cat "$variant.log"
    [[ "$result" -eq "$expected" ]] && grep -Fq "$message" "$variant.log"
}

run_checks() {
    if [[ "${1:-}" == --counterexamples ]]; then
        counterexample DaemonOwnership Serialized INVARIANT ReleasePreservesSuccessor &&
            counterexample DaemonOwnership SocketStop INVARIANT StopTargetsIntendedDaemon &&
            counterexample CommandHistory Durable INVARIANT AcknowledgedSurvives &&
            counterexample CommandHistory Durable INVARIANT UnlinkedSurvives &&
            counterexample HistoryPowerLoss SyncCommit INVARIANT PowerAckSurvives &&
            counterexample HistoryPowerLoss SyncCommit INVARIANT PowerReplaySurvives &&
            counterexample HistoryPowerLoss SyncCommit INVARIANT PowerSpoolSurvives &&
            counterexample HistoryPowerLoss SyncPayload INVARIANT PowerSpoolSurvives &&
            counterexample HistoryPowerLoss SyncDirectory INVARIANT PowerSpoolSurvives &&
            counterexample HistoryBatch WaitForSync INVARIANT AckAfterSync &&
            counterexample HistoryBatch WaitForSync INVARIANT UnlinkAfterSync &&
            counterexample HistoryBatch FixedDeadline PROPERTY CollectionEnds &&
            counterexample HistoryBatch KeepValidOnReject INVARIANT MixedCommitReportsValid &&
            counterexample HistoryBatch ExcludeRejectedReceipts INVARIANT RejectedReplayRetained &&
            counterexample HistoryBatch AbortReportsFailure INVARIANT SuccessReceiptsFollowCommit &&
            counterexample HistoryMigration RetryFailedImport PROPERTY LegacyHistoryRecovers &&
            counterexample HistoryMigration KeepExistingTarget INVARIANT ExistingTargetRetained &&
            counterexample HistoryMigration VerifyBeforePublish INVARIANT NoPartialPublication &&
            counterexample BashHistory ConsumeArm INVARIANT AtMostOneStart &&
            counterexample BashHistory ArmAfterHooks INVARIANT EligibleLinesRecorded &&
            counterexample BashHistory ClearPending INVARIANT EndsMatchStarts &&
            counterexample BashHistory RejectAmbiguousRepeats INVARIANT HiddenLinesStayOut &&
            counterexample BashHistory SampleAfterHooks INVARIANT HiddenLinesStayOut &&
            counterexample CacheProgress RememberOverflow PROPERTY RequestedRefreshFinishes &&
            counterexample LivePrompt GuardRender INVARIANT NoStalePaint &&
            counterexample LivePrompt GuardCollapse INVARIANT CollapseSurvivesCompletion &&
            counterexample LivePrompt GuardContinuation INVARIANT NoResetDuringContinuation &&
            counterexample ZshTerminal RestoreOnInterrupt INVARIANT TtyRestored &&
            counterexample ZshTerminal PreserveTruncatedInput INVARIANT TypeaheadPreserved &&
            counterexample ZshTerminal SweepLate INVARIANT NoLeakedReport &&
            counterexample ZshTerminal LingerLate INVARIANT NoLeakedReport &&
            counterexample ZshTerminal RecheckGeometry INVARIANT RewriteUsesSavedGeometry &&
            counterexample ZshCursorCycles StopAfterUnresolvedReport INVARIANT PreserveEarlierRows &&
            counterexample ZshAcceptLine BreakWrapperCycle PROPERTY EnterFinishes &&
            counterexample ZshHistory KeepCommandStatus INVARIANT EndKeepsStatus &&
            counterexample ZshHistory ClearEndedId INVARIANT EndUsesCurrentId &&
            counterexample EvictionProgress LocalCutoff PROPERTY QuietSnapshotEventuallyInstalls &&
            counterexample ColdWaiters ReclaimExpired PROPERTY NewCallerReceivesSnapshot &&
            counterexample SpoolProgress SkipFailed PROPERTY LaterCommandsFinish &&
            counterexample RedrawDelivery KeepRetrying PROPERTY FinalVersionEventuallyPaints &&
            counterexample LiveCache IdleSample PROPERTY FinalEditEventuallyPaints &&
            counterexample LiveCache GuardWatchGeneration INVARIANT OldWatchCallbackIgnored &&
            counterexample RepositoryIdentity ValidateScan INVARIANT NoMixedScan &&
            counterexample RepositoryIdentity MatchLookup INVARIANT NoWrongLookup &&
            counterexample PromptDeadline DeadlineWins PROPERTY TightBudgetReturns &&
            counterexample PromptDeadline DeadlineWins INVARIANT NoLateFullReply &&
            counterexample SpoolCapacity Serialized INVARIANT BoundedSpool &&
            counterexample WatchCoverage FanOut INVARIANT Routing &&
            counterexample WatchCoverage KeepShared INVARIANT WatchRetained &&
            counterexample WatchCoverage RespectBudget INVARIANT Bounded &&
            counterexample WatchCoverage Replan PROPERTY NewDirEventuallyWatched &&
            counterexample WatchReplacement KeepDiscovery INVARIANT WatchTracksDiscovery &&
            counterexample WatchReplacement VerifyEpoch INVARIANT NoObsoleteSnapshot &&
            counterexample StalledRefresh ShareRequests INVARIANT UniqueRefresh &&
            counterexample StalledRefresh HonorBudget PROPERTY CallerEventuallyGetsReply &&
            counterexample RefreshRecovery HasTimeout PROPERTY HealthyRepoRecovers &&
            counterexample RefreshRecovery ReapBeforeReuse INVARIANT BoundedScans &&
            counterexample RefreshRecovery DiscardExpired INVARIANT NoExpiredPublication &&
            counterexample RefreshRecovery HonorBudget INVARIANT CallerBudgetPreserved &&
            counterexample LateRefresh RewatchOnDispatch INVARIANT InvalidatedScanRejected &&
            counterexample LateRefresh OrderResults INVARIANT NoRegression &&
            counterexample SpoolReservations ReserveAtStart INVARIANT ReservedUntilEndOrLease &&
            counterexample SpoolReservations PreserveOnRestart INVARIANT ReservedUntilEndOrLease &&
            counterexample SpoolReservations ConsumeSlot INVARIANT ProtectedEndFits &&
            counterexample SpoolReservations ReapExpired PROPERTY AbandonedSlotsExpire
    else
        check GitCache GitCache &&
            check GitCache GitCacheEviction &&
            check GitCache GitCacheBranchCycle &&
            check DaemonOwnership DaemonOwnership &&
            check CommandHistory CommandHistory &&
            check HistoryPowerLoss HistoryPowerLoss &&
            check HistoryBatch HistoryBatch &&
            check HistoryMigration HistoryMigration &&
            check BashHistory BashHistory &&
            check CacheProgress CacheProgress &&
            check LivePrompt LivePrompt &&
            check ZshTerminal ZshTerminal &&
            check ZshCursorCycles ZshCursorCycles &&
            check ZshAcceptLine ZshAcceptLine &&
            check ZshHistory ZshHistory &&
            check EvictionProgress EvictionProgress &&
            check ColdWaiters ColdWaiters &&
            check SpoolProgress SpoolProgress &&
            check RedrawDelivery RedrawDelivery &&
            check LiveCache LiveCache &&
            check RepositoryIdentity RepositoryIdentity &&
            check PromptDeadline PromptDeadline &&
            check SpoolCapacity SpoolCapacity &&
            check WatchCoverage WatchCoverage &&
            check WatchReplacement WatchReplacement &&
            check StalledRefresh StalledRefreshOne &&
            check StalledRefresh StalledRefresh &&
            check RefreshRecovery RefreshRecovery &&
            check LateRefresh LateRefresh &&
            check SpoolReservations SpoolReservations
    fi
}

if (cd "$run_dir" && run_checks "${2:-}"); then
    rm -rf -- "$run_dir"
else
    result=$?
    echo "TLC artifacts: $run_dir" >&2
    exit "$result"
fi
