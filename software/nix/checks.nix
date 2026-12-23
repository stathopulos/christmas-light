{
  pkgs,
  rust,
  workspace,
  bluetooth,
}:
let
  args = workspace // {
    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = bluetooth;
    cargoExtraArgs = "--frozen --workspace --all-features";
    CARGO_PROFILE = "dev";
    CARGO_PROFILE_DEV_DEBUG = "0";
  };
  cached = args // {
    cargoArtifacts = rust.buildDepsOnly args;
    doInstallCargoArtifacts = false;
  };
in
pkgs.linkFarm "workspace-checks" {
  fmt = rust.cargoFmt (
    workspace
    // {
      cargoExtraArgs = "--all";
      doInstallCargoArtifacts = false;
    }
  );
  lint = rust.cargoClippy (
    cached
    // {
      cargoClippyExtraArgs = "--all-targets -- -D warnings";
    }
  );
  docs = rust.cargoDoc (cached // { RUSTDOCFLAGS = "-D warnings"; });
  doctests = rust.cargoDocTest cached;
  # Run the test suite once, with coverage instrumentation.
  tests = rust.cargoNextest (
    args
    // {
      # LLVM instrumentation changes the dependency builds. Avoid a second target cache for coverage.
      cargoArtifacts = null;
      doInstallCargoArtifacts = false;
      withLlvmCov = true;
      cargoLlvmCovExtraArgs = "--lcov --output-path $out/coverage --remap-path-prefix";
      cargoNextestExtraArgs = "--profile ci";
    }
  );
  features = rust.mkCargoDerivation (
    workspace
    // {
      cargoArtifacts = null;
      doInstallCargoArtifacts = false;
      buildPhaseCargoCommand = ''
        for features in "" alloc serde std; do
          cargo check --frozen -p bulb-core --no-default-features --features "$features"
        done
      '';
    }
  );
}
