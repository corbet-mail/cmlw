#!/usr/bin/env bash
# The files of a cmlw release, made by the release run (`cidr release build`; the tests ran on the commit): the mail-names
# Worker as it is in the commit (it needs no build) and the settings sync (.ci/release-build.sh). The version and the output directory come from the release run;
# promotion adds SHA256SUMS.
set -euo pipefail
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
root=$(git rev-parse --show-toplevel)
git -C "$root" show HEAD:worker/mail-names.mjs > "$CIDR_RELEASE_DIR/cmlw-mail-names-${CIDR_RELEASE_VERSION}.mjs"
bash "$root/.ci/release-build.sh"
