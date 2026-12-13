# Catalog of inference snap appliances

One manifest per appliance that `scaleway-client inference-snap build` can
produce: a Canonical inference snap behind an authenticated,
OpenAI-compatible HTTPS endpoint, captured as a reusable snapshot.

```
scaleway-client inference-snap build --manifest appliances/<file> --dry-run
scaleway-client inference-snap build --manifest appliances/<file>
scaleway-client inference-snap deploy --artifact <name>
scaleway-client inference-snap destroy --env <name> [--delete-snapshot]
```

| File | Snap | Hardware | Model served | Status |
|---|---|---|---|---|
| `smollm2.toml` | `smollm2` | CPU, `POP2-2C-8G` | `smollm2-135m` | Validated live, 13 December 2026 |
| `qwen3-6.toml` | `qwen3-6` | GPU, `L4-1-24G` then `L40S-1-48G` | `qwen3.6-35b-a3b` | Validated live, 13 December 2026 |
| `smollm3.toml` | `smollm3` (beta channel, not in the inference snaps documentation) | GPU, `L4-1-24G`, `L40S-1-48G`, `H100-1-80G` | `smollm3-3b` | Validated live on all three, 13 December 2026 |
| `nemotron-3-nano.toml` | `nemotron-3-nano` | GPU, `L40S-1-48G`, `L40S-2-48G`, `H100-1-80G` | read at build time | Not built yet |

A manifest is a description, not a resource: the snapshots built from
these files during validation were deleted afterwards. Building one rents
instances and leaves a snapshot that bills as storage; the build prints an
estimate first (`docs/estimates.md`).

Before a build, set `[ssh] key_ref` to a private key whose public key is
registered in your Scaleway project, and `[compute] zone` to your zone.

Any other documented inference snap needs no file at all:
`scaleway-client inference-snap build <snap>`, and
`scaleway-client inference-snap snaps` lists them. Add a file here when the
defaults do not fit, or to record an appliance that was validated. The
keys are explained in `docs/inference-appliance.md`.
