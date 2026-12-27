{ pkgs, crane }:
let
  inherit (pkgs) lib;
  inherit (pkgs.stdenv.hostPlatform) isLinux;
  canonical = pkgs.stdenv.hostPlatform.system == "x86_64-linux";
  toolchain = pkgs.rust-bin.fromRustupToolchainFile ../rust-toolchain.toml;
  rust = (crane.mkLib pkgs).overrideToolchain toolchain;
  bluetooth = lib.optionals isLinux [ pkgs.dbus ];
  serial = lib.optionals isLinux [ pkgs.udev ];
  firmware = import ./firmware.nix {
    inherit
      pkgs
      rust
      toolchain
      bluetooth
      serial
      ;
  };

  workspace = {
    pname = "bulb";
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../.cargo
        ../.config
        ../Cargo.toml
        ../Cargo.lock
        ../crates
        ../xtask
      ];
    };
    strictDeps = true;
  };
  mkCli =
    ble:
    rust.buildPackage (
      workspace
      // {
        pname = if ble then "bulb" else "bulb-headless";
        meta.mainProgram = "bulb";
        cargoExtraArgs =
          "--frozen -p bulb-cli" + lib.optionalString (!ble) " -p bulb-client --no-default-features";
        nativeBuildInputs = lib.optional (isLinux && ble) pkgs.pkg-config;
        buildInputs = lib.optionals ble bluetooth;
      }
    );
  cli = mkCli true;
  headless = mkCli false;

  wasm = workspace // {
    pname = "bulb-web";
    CARGO_PROFILE_RELEASE_OPT_LEVEL = "z";
    CARGO_BUILD_TARGET = "wasm32-unknown-unknown";
    cargoExtraArgs = "--frozen -p bulb-web -p bulb-web-update";
    doCheck = false;
  };
  wasmDeps = rust.buildDepsOnly wasm;
  trunkTools = (builtins.fromTOML (builtins.readFile ../crates/bulb-web/Trunk.toml)).tools;
  bindgen = pkgs."wasm-bindgen-cli_${lib.replaceStrings [ "." ] [ "_" ] trunkTools.wasm_bindgen}";
  web =
    assert trunkTools.wasm_opt == "version_${pkgs.binaryen.version}";
    rust.buildTrunkPackage (
      wasm
      // {
        cargoArtifacts = wasmDeps;
        nativeBuildInputs = [ pkgs.nodejs ];
        wasm-bindgen-cli = bindgen;
        trunkExtraBuildArgs = "--frozen=true --offline=true --minify=true";
        preBuild = "cd crates/bulb-web";
        postBuild = ''
          node --check dist/ble_bridge.js
          cargo build --frozen --release -p bulb-web-update --target wasm32-unknown-unknown
          mkdir dist/update
          cp ../bulb-web-update/page/* dist/update/
          node --check dist/update/page.js
          node --check dist/update/worker.js
          wasm-bindgen --target web --no-typescript --out-dir dist/update --out-name sender \
            ../../target/wasm32-unknown-unknown/release/bulb_web_update.wasm
          wasm-opt -Oz dist/update/sender_bg.wasm -o dist/update/sender_bg.wasm
        '';
      }
    );
  flasher = pkgs.callPackage ./flasher.nix { firmware = firmware.production; };
  # Everything GitHub Pages serves. Each tool is a self-contained directory.
  site = pkgs.runCommand "bulb-site" { } ''
    cp -r --no-preserve=mode ${web} "$out"
    cp -r ${flasher} "$out/flash"
  '';
in
{
  packages = {
    default = cli;
    inherit cli headless web;
    smoke-web = rust.buildPackage (
      workspace
      // {
        pname = "smoke-web";
        meta.mainProgram = "smoke-web";
        cargoExtraArgs = "--frozen -p smoke-web";
        doCheck = false;
        CARGO_PROFILE = "dev";
        CARGO_PROFILE_DEV_DEBUG = "0";
      }
    );
    fw-test = firmware.runner;
    firmware = firmware.production;
    inherit flasher;
  }
  // lib.optionalAttrs canonical {
    inherit site;
    esp-qemu = firmware.qemu;
    verify-firmware = firmware.verify;
  };

  checks = {
    workspace = import ./checks.nix {
      inherit
        pkgs
        rust
        workspace
        bluetooth
        ;
    };
    inherit cli headless;
    web = rust.cargoClippy (
      wasm
      // {
        cargoArtifacts = wasmDeps;
        cargoClippyExtraArgs = "-- -D warnings";
        doInstallCargoArtifacts = false;
      }
    );
    web-bundle = web;
    inherit (firmware) pcb;
  }
  // lib.optionalAttrs canonical {
    inherit site;
    firmware = firmware.quality;
    inherit (firmware) emulation;
  };

  devShells = {
    default = pkgs.mkShell {
      packages = [
        toolchain
        pkgs.pkg-config
        pkgs.cargo-nextest
        pkgs.cargo-llvm-cov
        pkgs.cargo-mutants
      ];
      buildInputs = bluetooth;
    };
    web = pkgs.mkShell {
      packages = [
        toolchain
        pkgs.trunk
        pkgs.binaryen
        bindgen
        pkgs.nodejs
      ];
      TRUNK_SKIP_VERSION_CHECK = "true";
    };
    firmware = pkgs.mkShell {
      packages = [
        toolchain
        pkgs.pkg-config
        pkgs.espflash
      ]
      ++ lib.optional canonical firmware.qemu;
      buildInputs = bluetooth ++ serial;
      ESPFLASH_SKIP_UPDATE_CHECK = "true";
    };
  };
}
