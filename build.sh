#!/bin/sh
set -eu
cd "$(dirname "$0")"
cargo build --release --locked
plugin=local.miccontrol.sdPlugin
mkdir -p target/package
cp -R "$plugin" target/package/
cp target/release/miccontrol "target/package/$plugin/"
cd target/package
bsdtar --format zip -cf ../MicControl.streamDeckPlugin "$plugin"
