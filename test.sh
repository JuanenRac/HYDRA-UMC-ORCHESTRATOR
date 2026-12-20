#!/usr/bin/env bash
# Copyright (C) 2026 JuanenRac (Electro Hobby 3D) <electrohobby3d@gmail.com>
# GPL-3.0-or-later - see LICENSE
# HYDRA-UMC-ORCHESTRATOR test launcher: the tests and the checks of build-test, shown in a live panel; the version is never changed. GPL-3.0-or-later.
PRETTY_MODE=test exec bash "$(dirname "$0")/build-test.sh" "$@"
