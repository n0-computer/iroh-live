#!/usr/bin/env bash
# Installs the system libraries for a full Linux workspace build.
# release.yml keeps its own list, which adds JACK.
set -euo pipefail

sudo apt-get update
sudo apt-get install -y --no-install-recommends \
    libasound2-dev libpipewire-0.3-dev libclang-dev \
    libegl-dev libgbm-dev libdrm-dev libfontconfig-dev \
    libva-dev nasm
