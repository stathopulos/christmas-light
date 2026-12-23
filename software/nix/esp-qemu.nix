# Espressif's fork supplies the esp32c3 machine and its mask ROM.
{
  stdenvNoCC,
  fetchurl,
  autoPatchelfHook,
  pixman,
  libgcrypt,
  SDL2,
  zlib,
  libslirp,
}:
stdenvNoCC.mkDerivation {
  pname = "esp-qemu";
  version = "9.2.2-20261109";
  src = fetchurl {
    url = "https://github.com/espressif/qemu/releases/download/esp-develop-9.2.2-20261109/qemu-riscv32-softmmu-esp_develop_9.2.2_20261109-x86_64-linux-gnu.tar.xz";
    sha256 = "afa59465495295b8aa4f804768983fa30b0bbf33d0f68a047f9caa436b9164c0";
  };
  nativeBuildInputs = [ autoPatchelfHook ];
  buildInputs = [
    pixman
    libgcrypt
    SDL2
    zlib
    libslirp
  ];
  installPhase = ''
    install -Dm755 bin/qemu-system-riscv32 "$out/bin/qemu-system-riscv32"
    install -Dm644 share/qemu/esp32c3-rom.bin "$out/share/qemu/esp32c3-rom.bin"
  '';
  meta.platforms = [ "x86_64-linux" ];
}
