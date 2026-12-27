{
  pkgs,
  rust,
  toolchain,
  bluetooth,
  serial,
}:
let
  inherit (pkgs.lib) fileset;
  device = ../firmware/bulb-fw-esp32c3;
  # The Git version of trouble-host includes a README from outside its own directory. An empty one
  # will do, because it is only documentation.
  addReadme = "touch $out/README.md";
  src = fileset.toSource {
    root = ../.;
    fileset = fileset.unions [
      ../.cargo
      ../Cargo.toml
      ../crates/bulb-core
      ../firmware/.cargo
      ../firmware/Cargo.toml
      ../firmware/bulb-fw-core
      device
    ];
  };
  deviceArgs = {
    inherit src;
    version = (builtins.fromTOML (builtins.readFile (device + "/Cargo.toml"))).package.version;
    # Copy the locked sources into the sandbox. The device never consumes a prebuilt target directory.
    cargoRoot = "firmware/bulb-fw-esp32c3";
    cargoDeps =
      (pkgs.rustPlatform.importCargoLock {
        lockFile = device + "/Cargo.lock";
        # The commits in the lockfile pin the Git dependencies.
        allowBuiltinFetchGit = true;
      }).overrideAttrs
        (old: {
          buildCommand = old.buildCommand + "\n" + addReadme;
        });
    nativeBuildInputs = [
      toolchain
      pkgs.rustPlatform.cargoSetupHook
    ];
    dontFixup = true;
    strictDeps = true;
  };
  # Cargo runs this in place of rustc. Cargo's hashes contain the host platform and the build
  # directory, and they decide symbol names and the order of code in the image.
  rustc = pkgs.writeShellScript "firmware-rustc" ''
    set -o pipefail
    if [[ $2 == -vV ]]; then
      # Goes into file names, which rustc sorts crates by. Cargo leaves the host out for crates that
      # run on the bulb, but not for the build scripts and macros they depend on.
      "$@" | sed 's/^host: .*/host: x86_64-unknown-linux-gnu/'
    else
      exec "''${@/#metadata=*/metadata=$CARGO_PKG_NAME-$CARGO_PKG_VERSION}"
    fi
  '';
  image =
    qemu:
    pkgs.stdenv.mkDerivation (
      deviceArgs
      // {
        pname = if qemu then "bulb-fw-qemu" else "bulb-fw-esp32c3";
        nativeBuildInputs = deviceArgs.nativeBuildInputs ++ [ pkgs.espflash ];
        # Keep debug info without retaining the compiler or source trees in the firmware closure.
        allowedReferences = [ ];
        env = {
          ESPFLASH_SKIP_UPDATE_CHECK = "true";
          RUSTC_WRAPPER = rustc;
          # Goes into the ELF. The default contains a path or URL from the machine that built the linker.
          LLD_VERSION = "Linker: LLD from Rust ${toolchain.version}";
        };
        buildPhase = ''
          export CARGO_TARGET_DIR="$NIX_BUILD_TOP/target"
          cd "$cargoRoot"
          cargo build --frozen --release ${pkgs.lib.optionalString qemu "--no-default-features --features qemu"} \
            --config "build.rustflags = [
              '--remap-path-prefix=${toolchain}=/rust',
              '--remap-path-prefix=$NIX_BUILD_TOP/source=/src',
              '--remap-path-prefix=$NIX_BUILD_TOP/cargo-vendor-dir=/cargo',
              '--remap-path-prefix=$NIX_BUILD_TOP/target=/target',
            ]"
        '';
        installPhase = ''
          mkdir -p "$out"
          cp "$CARGO_TARGET_DIR/riscv32imc-unknown-none-elf/release/bulb-fw-esp32c3" "$out/firmware.elf"
          cp partitions.csv bootloader/bootloader.bin "$out/"
          cd "$out"
          flags=(save-image --chip esp32c3 --flash-size 4mb --partition-table partitions.csv --bootloader bootloader.bin)
          espflash "''${flags[@]}" --merge firmware.elf merged.bin
          espflash "''${flags[@]}" firmware.elf app.bin
          sha256sum firmware.elf app.bin merged.bin partitions.csv bootloader.bin > SHA256SUMS
        '';
      }
    );
  hostFiles = fileset.unions [
    ../.cargo
    ../Cargo.toml
    ../crates/bulb-core
    ../crates/bulb-client
    ../crates/bulb-update
    ../crates/bulb-testkit
    (fileset.difference ../firmware device)
  ];
  host = {
    pname = "bulb-fw-test";
    src = fileset.toSource {
      root = ../.;
      fileset = hostFiles;
    };
    cargoLock = ../firmware/Cargo.lock;
    cargoVendorDir = rust.vendorCargoDeps {
      cargoLock = ../firmware/Cargo.lock;
      overrideVendorGitCheckout = _: crates: crates.overrideAttrs { postInstall = addReadme; };
    };
    version = (builtins.fromTOML (builtins.readFile ../firmware/Cargo.toml)).workspace.package.version;
    postUnpack = ''sourceRoot="$sourceRoot/firmware"'';
    cargoExtraArgs = "--frozen --workspace --all-features";
    CARGO_PROFILE = "dev";
    CARGO_PROFILE_DEV_DEBUG = "0";
    strictDeps = true;
    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = bluetooth ++ serial;
  };
  hostDeps = rust.buildDepsOnly host;
  llvmTools = pkgs.rust-bin.stable.${toolchain.version}.llvm-tools-preview;
  llvmSize = "${llvmTools}/lib/rustlib/${pkgs.stdenv.hostPlatform.rust.rustcTarget}/bin/llvm-size";
in
rec {
  production = image false;
  emulated = image true;
  qemu = pkgs.callPackage ./esp-qemu.nix { };
  runner = rust.buildPackage (
    host
    // {
      cargoArtifacts = hostDeps;
      # `tests` runs the suite.
      doCheck = false;
      meta.mainProgram = "bulb-fw-test";
      nativeBuildInputs = host.nativeBuildInputs ++ [ pkgs.makeWrapper ];
      postFixup = ''
        wrapProgram "$out/bin/bulb-fw-test" \
          --set LLVM_SIZE ${llvmSize} \
          --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.espflash ]}
      '';
    }
  );
  # Compare the firmware with the KiCad boards. Nothing else is rebuilt when a board changes.
  pcb = rust.cargoTest (
    host
    // {
      pname = "bulb-fw-pcb";
      src = fileset.toSource {
        root = ../../.;
        fileset = fileset.unions [
          hostFiles
          ../../pcb/controller/controller.kicad_pcb
          ../../pcb/leds/leds.kicad_pcb
        ];
      };
      postUnpack = ''sourceRoot="$sourceRoot/software/firmware"'';
      cargoArtifacts = null;
      doInstallCargoArtifacts = false;
      cargoExtraArgs = "--frozen -p bulb-fw-pcb";
      nativeBuildInputs = [ ];
      buildInputs = [ ];
    }
  );
  # Run the test suite once, with coverage instrumentation.
  tests = rust.cargoNextest (
    host
    // {
      cargoArtifacts = hostDeps;
      doInstallCargoArtifacts = false;
      withLlvmCov = true;
      # Only the workspace is instrumented, so the prebuilt dependencies still fit.
      CARGO_LLVM_COV_TARGET_DIR = "target";
      cargoLlvmCovExtraArgs = "--lcov --output-path $out/coverage --remap-path-prefix";
      # The boards are only in the source of `pcb` above.
      cargoNextestExtraArgs = "--no-fail-fast --exclude bulb-fw-pcb";
    }
  );
  verify = pkgs.writeShellApplication {
    name = "verify-firmware";
    text = ''
      exec ${runner}/bin/bulb-fw-test verify ${production} \
        --qemu-bin ${qemu}/bin/qemu-system-riscv32 --qemu-image ${emulated}/merged.bin "$@"
    '';
  };
  emulation = pkgs.runCommand "firmware-emulation" { } ''
    ${verify}/bin/verify-firmware
    touch "$out"
  '';
  quality = pkgs.linkFarm "firmware-checks" {
    inherit runner tests;
    host = rust.mkCargoDerivation (
      host
      // {
        cargoArtifacts = hostDeps;
        doInstallCargoArtifacts = false;
        buildPhaseCargoCommand = ''
          cargo fmt --check
          cargo clippy ${host.cargoExtraArgs} --all-targets -- -D warnings
          for features in "" alloc; do
            cargo check --frozen -p bulb-fw-core --no-default-features --features "$features"
            cargo check --frozen -p bulb-fw-core --no-default-features --features "$features" --target riscv32imc-unknown-none-elf
          done
        '';
      }
    );
    device = pkgs.stdenv.mkDerivation (
      deviceArgs
      // {
        pname = "bulb-fw-device-checks";
        buildPhase = ''
          cd "$cargoRoot"
          cargo fmt --check
          cargo clippy --frozen --release -- -D warnings
          cargo clippy --frozen --release --no-default-features --features qemu -- -D warnings
        '';
        installPhase = ''touch "$out"'';
      }
    );
  };
}
