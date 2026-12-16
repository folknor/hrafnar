# Changelog

Changes that affect how you use `hrafnar`: flags, commands, config format and
output. Each entry says what to do if you relied on the old behaviour.

## Unreleased

- New harness `agy`, Google's Antigravity CLI. An `agy` profile entry takes
  `model` (`gemini-4-neon-low`, `-medium` or `-high`; `gemini-4-neon-low`
  when omitted), `env`, `sandbox` (`workspace-write` or
  `danger-full-access`; agy's own settings when omitted) and
  `writable_roots` with `workspace-write`, and refuses `effort` and
  `config`. A turn agy cuts short on a permission denial fails the run.
  A running agy turn can't yet be interrupted or messaged.

## 0.1.0

Initial release.
