#!/usr/bin/env bash
# Rebuild the StandardFirmata images the app flashes
# (crates/microflow-core/src/flasher/firmware/<board>.hex) from the bundled
# source (apps/web/src-tauri/src/flasher/hex/StandardFirmata/), inside a
# throwaway Docker container: nothing is installed on the host.
#
#   scripts/build-firmata.sh            # rebuild all five images in place
#   OUT=/some/dir scripts/build-firmata.sh   # write them elsewhere instead
#
# Everything the output depends on is pinned below. The AVR core matches
# AVR_CORE_VERSION in .github/workflows/sketch-compile.yml; the Firmata
# library is the release whose examples/StandardFirmata the bundled sketch was
# derived from (2.5.9: the bundled sketch differs from it by the ws2812 /
# node-pixel additions and Microflow's extensions, listed at its top).
#
# After a rebuild that changes behaviour, raise MICROFLOW_FIRMWARE_*_VERSION in
# StandardFirmata.ino and BUNDLED_FIRMWARE_VERSION in
# crates/microflow-core/src/flasher/firmware.rs together, so the app offers the
# new image to boards that run an older one.
set -euo pipefail

IMAGE="${IMAGE:-debian:bookworm-slim}"
ARDUINO_CLI_VERSION="1.1.1"
AVR_CORE_VERSION="1.8.6"
FIRMATA_VERSION="2.5.9"
SERVO_VERSION="1.2.2"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$ROOT/apps/web/src-tauri/src/flasher/hex/StandardFirmata"
OUT="${OUT:-$ROOT/crates/microflow-core/src/flasher/firmware}"
mkdir -p "$OUT"

# image name -> FQBN. The Nano image is built for the Nano (not the Uno) so the
# board define matches; the bootloader option does not change the sketch.
BOARDS="uno=arduino:avr:uno nano=arduino:avr:nano:cpu=atmega328old mega=arduino:avr:mega:cpu=atmega2560 leonardo=arduino:avr:leonardo micro=arduino:avr:micro"

docker run --rm \
  -e ARDUINO_CLI_VERSION="$ARDUINO_CLI_VERSION" \
  -e AVR_CORE_VERSION="$AVR_CORE_VERSION" \
  -e FIRMATA_VERSION="$FIRMATA_VERSION" \
  -e SERVO_VERSION="$SERVO_VERSION" \
  -e BOARDS="$BOARDS" \
  -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
  -v "$SRC:/src:ro" \
  -v "$OUT:/out" \
  "$IMAGE" bash -euo pipefail -c '
    apt-get update -qq >/dev/null
    apt-get install -y -qq --no-install-recommends curl ca-certificates >/dev/null
    case "$(uname -m)" in
      aarch64) cli_arch=ARM64 ;;
      x86_64) cli_arch=64bit ;;
      *) echo "unsupported container arch $(uname -m)" >&2; exit 1 ;;
    esac
    curl -fsSL "https://downloads.arduino.cc/arduino-cli/arduino-cli_${ARDUINO_CLI_VERSION}_Linux_${cli_arch}.tar.gz" \
      | tar xz -C /usr/local/bin arduino-cli
    arduino-cli core update-index >/dev/null
    arduino-cli core install "arduino:avr@${AVR_CORE_VERSION}" >/dev/null
    arduino-cli lib update-index >/dev/null
    arduino-cli lib install "Firmata@${FIRMATA_VERSION}" "Servo@${SERVO_VERSION}" >/dev/null

    # The source directory also holds StandardFirmataPlus.ino, which would be
    # concatenated into the sketch: copy only what StandardFirmata uses. The
    # fixed path keeps __FILE__ (embedded as the firmware name) reproducible.
    sketch=/work/StandardFirmata
    mkdir -p "$sketch"
    cp /src/StandardFirmata.ino /src/*.cpp /src/*.h "$sketch/"

    for entry in $BOARDS; do
      name="${entry%%=*}"
      fqbn="${entry#*=}"
      echo "== $name ($fqbn)"
      arduino-cli compile --fqbn "$fqbn" --output-dir "/build/$name" "$sketch" | grep -E "^(Sketch|Global)" 
      cp "/build/$name/StandardFirmata.ino.hex" "/out/$name.hex"
      chown "$HOST_UID:$HOST_GID" "/out/$name.hex"
    done
  '

echo "Images written to $OUT"
