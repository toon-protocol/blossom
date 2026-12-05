#!/usr/bin/env bash
# Fetches the pinned PocketIC server into .pocket-ic/ and checks its sha256 before it can run.
# Prints the path of the binary on stdout; the tests find it through POCKET_IC_BIN.
set -euo pipefail

VERSION=16.1.0
SHA256_X86_64_LINUX=131219d90dcf9bf6f3ed8ee02d8f55504ea24a6db382f5680675b7bd6b7ed3bf
SHA256_ARM64_LINUX=83e16ef92cafab5a0b155b8db868c28191b92915e4fba04c76544cca09081ab1

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) platform=x86_64-linux expected=$SHA256_X86_64_LINUX ;;
  Linux-aarch64 | Linux-arm64) platform=arm64-linux expected=$SHA256_ARM64_LINUX ;;
  *) echo "no pinned PocketIC for $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

root=$(cd "$(dirname "$0")/.." && pwd)
dir=$root/.pocket-ic/$VERSION-$platform
bin=$dir/pocket-ic
mkdir -p "$dir"

if [[ -x $bin && -f $dir/.verified ]]; then
  echo "$bin"
  exit 0
fi

curl --fail --silent --show-error --location \
  "https://github.com/dfinity/pocketic/releases/download/$VERSION/pocket-ic-$platform.gz" \
  --output "$dir/pocket-ic.gz"
actual=$(sha256sum "$dir/pocket-ic.gz" | cut -d' ' -f1)
if [[ $actual != "$expected" ]]; then
  rm -f "$dir/pocket-ic.gz"
  echo "PocketIC $VERSION $platform: sha256 is $actual, expected $expected" >&2
  exit 1
fi
gunzip --force "$dir/pocket-ic.gz"
chmod +x "$bin"
touch "$dir/.verified"
echo "$bin"
