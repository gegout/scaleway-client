#!/bin/sh
# Read by application-hello-script.toml at registration. Safe to repeat.
set -eu
mkdir -p /opt/hello
printf 'hello from %s\n' "$(hostname)" > /opt/hello/greeting
