# Changelog

This file follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

The first release will hold:

- `airspaced`, a Linux scheduler that runs builds and tests as graphs of shards on the host's idle
  capacity and records why each one waits
- `aspc`, the command-line client, with a local fallback for some commands when no daemon runs
- profiles that set how much of the machine airspace may use
- install, upgrade and roll back as two systemd user units
- a web dashboard protected by a token
- a Claude Code plugin that routes heavy commands through `aspc`
