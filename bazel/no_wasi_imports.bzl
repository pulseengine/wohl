"""Portability gate: the component must import no WASI interfaces.

The verified engines are no_std, but a std binding glue makes the final
component import 14 WASI 0.2/0.3 interfaces (wasi:io/*, wasi:cli/*,
wasi:clocks/*) that no monitor calls, which keeps the components off
hosts without WASI — the STM32 hub target (wohl#140). This rule prints
the component's world with the pinned toolchain's wasm-tools and fails
the build on any `import wasi:` line, so plain `bazel build //:all`
carries the check. The allowed imports are the canonical async
built-ins only, which every P3 host provides.
"""

load("@rules_wasm_component//providers:providers.bzl", "WasmComponentInfo")

def _no_wasi_imports_impl(ctx):
    toolchain = ctx.toolchains["@rules_wasm_component//toolchains:wasm_tools_toolchain_type"]
    wasm_tools = toolchain.wasm_tools
    wasm_file = ctx.attr.component[WasmComponentInfo].wasm_file
    marker = ctx.actions.declare_file(ctx.label.name + ".no-wasi")
    ctx.actions.run_shell(
        tools = [wasm_tools],
        inputs = [wasm_file],
        outputs = [marker],
        arguments = [wasm_tools.path, wasm_file.path, marker.path],
        command = '"$1" component wit "$2" > "$3.wit" && ' +
                  'if grep -E "^[[:space:]]*import wasi:" "$3.wit"; then ' +
                  'echo "ERROR: component imports WASI interfaces (above); ' +
                  'the no_std glue must not link std (wohl#140)" >&2; exit 1; fi && ' +
                  ': > "$3"',
        mnemonic = "WohlNoWasiImports",
        progress_message = "Checking %{label} imports no WASI interfaces",
    )
    return [DefaultInfo(files = depset([marker]))]

no_wasi_imports = rule(
    implementation = _no_wasi_imports_impl,
    attrs = {
        "component": attr.label(
            providers = [WasmComponentInfo],
            mandatory = True,
            doc = "The wasm component whose world must contain no `import wasi:` line",
        ),
    },
    toolchains = ["@rules_wasm_component//toolchains:wasm_tools_toolchain_type"],
    doc = "Fails the build when the component imports any WASI interface.",
)
