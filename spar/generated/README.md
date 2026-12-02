# spar/generated/

WIT interface signatures **generated from the AADL model** in `../*.aadl` via
`spar codegen --format wit`.

Do not hand-edit. Regenerate after AADL changes:

```bash
spar codegen --root Wohl_Home::StarterHome.Deployed \
  --format wit --output /tmp/wohl-wit \
  spar/*.aadl
cp /tmp/wohl-wit/wit/*.wit spar/generated/
```

## Files

| File | Source process | Notes |
|---|---|---|
| `monitors.wit` | `Wohl_Firmware::HubMonitorProcess.Impl` | The verified monitor + dispatcher chain on the hub. |
| `ota.wit` | `Wohl_Firmware::OTAManagerProcess.Impl` | OTA delivery + attestation collection. |
| `matter.wit` | `Wohl_Matter::MatterBridgeProcess.Impl` | Matter Bridge component set, incl. the presence hold controller + HTTP actuator lane. |
| `*-fw.wit` (one per node instance) | `Wohl_Firmware::*FirmwareProcess.Impl` | Sensor-node firmware ports. spar ≥0.49 emits one file per deployed node instance (replacing the single example `fw.wit`); the `zu` infix in the filenames is spar's WIT-identifier escaping of `_` in instance names. |

## Relationship to `crates/*/wit/`

The per-crate WIT files under `crates/wohl-{leak,temp,air,door,power,alert}/wit/`
are hand-crafted **application interfaces** (semantic types, business rules,
init / process-event style entry points). They predate the spar-generates-WIT
convention adopted in 0.3.0.

The spar-generated files in this directory are the **architectural port
signatures** derived from AADL — one per AADL process. They sit one layer
below the application interfaces and are how a future wasm-componentized
bridge crate (or any future spar-driven component) would bind to its host.

Eventual convergence: the per-crate hand-crafted files should be replaced
with spar-generated ones once the AADL covers the application-level
interface surface (currently it only covers process ports). That's a
follow-up, not part of 0.3.0-architecture.
