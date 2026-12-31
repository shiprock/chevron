{
  description = "Powerline-styled path, git status, and tmux title segments";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      crane,
    }:
    let
      supportedSystems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];

      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;

      pkgsFor =
        system:
        import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };

      # Track CI's `dtolnay/rust-toolchain@stable`. Bumping rust-overlay
      # (via `nix flake update rust-overlay`) advances both the devShell
      # and the build in lockstep with what CI's stable resolves to.
      rustToolchainFor = system: (pkgsFor system).rust-bin.stable.latest.default;

      craneLibFor =
        system:
        (crane.mkLib (pkgsFor system)).overrideToolchain (rustToolchainFor system);

      buildFor =
        system:
        let
          pkgs = pkgsFor system;
          craneLib = craneLibFor system;
          commonArgs = {
            pname = "chevron";
            src =
              let
                binFilter = path: _type: builtins.match ".*\\.bin$" path != null;
                # insta snapshot files end in .snap; the cargo source filter
                # rejects them by default and tests fail in the sandbox.
                snapFilter = path: _type: builtins.match ".*\\.snap$" path != null;
              in
              pkgs.lib.cleanSourceWith {
                src = ./.;
                filter =
                  path: type:
                  (binFilter path type)
                  || (snapFilter path type)
                  || (craneLib.filterCargoSources path type);
              };
            strictDeps = true;
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.cmake
            ];
            buildInputs =
              [
                pkgs.openssl
              ]
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
                pkgs.apple-sdk_15
                pkgs.libiconv
              ];
          };
          # Dependencies build once per lockfile, not once per commit: the
          # build identifier below must not reach this derivation.
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
        in
        craneLib.buildPackage (
          commonArgs
          // {
            inherit cargoArtifacts;
            # Integration tests (tests/cli.rs) spawn subprocesses that hang
            # in the Nix sandbox, so only run unit tests during the build.
            cargoTestExtraArgs = "--lib";
            # Darwin builders can reject syscall filters even when a
            # plain sandbox profile is accepted.
            # Check that probes fail closed there. Only tests requiring a
            # successful probe need a normal macOS runner (also run in CI).
            ${if pkgs.stdenv.isDarwin then "checkPhaseCargoCommand" else null} = ''
              filters=()
              profile='(version 1)(allow default)(deny syscall-unix (with no-report) (syscall-number SYS_setpgid SYS_setsid SYS_posix_spawn))'
              if ! message=$(/usr/bin/sandbox-exec -p "$profile" /usr/bin/true 2>&1); then
                echo "$message"
                [[ "$message" == *"sandbox_apply: Operation not permitted"* ]] || exit 1
                echo "Checking that a denied profile leaves the command unexecuted"
                cat > "$TMPDIR/probe.toml" <<'EOF'
              [segments]
              order = ["custom_command", "character"]
              [segment.custom_command]
              command = 'echo ran > probe-started'
              cache_secs = 0
              timeout_ms = 5000
              EOF
                CHEVRON_CONFIG="$TMPDIR/probe.toml" CHEVRON_NO_DAEMON=1 \
                  target/release/chevron prompt 20 0 0 0 > "$TMPDIR/prompt"
                test -s "$TMPDIR/prompt"
                test ! -e probe-started
                filters=(
                  --skip process::tests::probe_drains_both_pipes_and_preserves_status
                  --skip process::tests::probe_exit_cleans_redirected_descendants_and_preserves_status
                  --skip process::tests::probe_grandchild_cannot_leave_the_group
                  --skip process::tests::probe_limits_include_stderr_and_descendants
                  --skip process::tests::renderer_cannot_block_on_an_unread_input_pipe
                  --skip segments::custom_command::tests::cache_never_reads_or_writes_through_symlinks
                  --skip segments::custom_command::tests::cache_refuses_symlinked_directory
                  --skip segments::custom_command::tests::cached_output_roundtrip
                  --skip segments::custom_command::tests::command_runs_in_requested_directory
                  --skip segments::custom_command::tests::late_command_cannot_replace_a_newer_cached_result
                  --skip segments::custom_command::tests::regression_cache_does_not_cross_directories
                  --skip segments::custom_command::tests::regression_cache_miss_prunes_entries_from_other_directories
                  --skip segments::custom_command::tests::regression_output_larger_than_pipe_is_drained
                  --skip segments::custom_command::tests::run_simple_command
                  --skip segments::custom_command::tests::short_command_ttl_does_not_prune_a_live_long_entry
                  --skip segments::custom_command::tests::uncached_without_cache_dir
                  --skip weather::location::tests::location_command_cannot_fall_through_to_the_network
                )
              fi
              cargoWithProfile test --locked --lib -- "''${filters[@]}"
            '';
            nativeCheckInputs = [ pkgs.zsh pkgs.bash ];
            # Read by build.rs into `chevron version`, doctor and the daemon
            # VERSION reply. The sandbox has no .git, so the flake's own
            # revision is passed in; a dirty tree carries the -dirty suffix.
            CHEVRON_BUILD_ID = self.shortRev or self.dirtyShortRev or "unknown";
          }
        );
    in
    {
      packages = forAllSystems (system: {
        default = buildFor system;
        chevron = buildFor system;
      });

      devShells = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
          rust = rustToolchainFor system;
        in
        {
          # Pinned rust + the deps needed to build chevron interactively.
          # Apple SDK is intentionally NOT pulled in here: rust-overlay's
          # rustc binds its own SDK via DEVELOPER_DIR and adding apple-sdk
          # collides with that. The crane build (above) still uses
          # apple-sdk_15 because it runs in its own sandbox.
          default = pkgs.mkShell {
            packages = [
              rust
              pkgs.pkg-config
              pkgs.cmake
              pkgs.openssl
              pkgs.lefthook
            ];
          };
        }
      );

      formatter = forAllSystems (system: nixpkgs.legacyPackages.${system}.nixfmt-tree);
    };
}
