#!/bin/sh
# List the names, never the values, of the CLAUDE* variables Claude Code puts
# in the environment of the commands it runs, for re-checking which one names
# the launching session (reference/claude.md, "The launching Claude Code
# session"). Run it from a Bash tool call inside a Claude Code session.
env | cut -d= -f1 | grep '^CLAUDE' | sort
