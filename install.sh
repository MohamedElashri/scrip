#!/bin/sh
set -eu
installer=$(mktemp)
trap 'rm -f -- "$installer"' EXIT
trap 'exit 1' HUP INT TERM
curl --fail --silent --show-error --location --retry 3 \
    --proto '=https' --proto-redir '=https' --tlsv1.2 \
    https://raw.githubusercontent.com/MohamedElashri/hlatex/v0.1.0/install.sh \
    --output "$installer"
sh "$installer" --with-scrip "$@"
