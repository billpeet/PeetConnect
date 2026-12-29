#!/bin/sh
# Installs PeetConnect for you alone, in ~/.local. Needs no root.
exec "$(dirname "$(readlink -f "$0")")/bin/peet" setup "$@"
