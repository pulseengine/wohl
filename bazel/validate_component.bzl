"""Component validation inside the build graph: wasm-tools validate --features all.

rules_wasm_component's `wasm_validate` runs wasm-tools validate with no
--features, and wasm-tools' default feature set is phase-4+ proposals
only — a valid P3 async component fails there for the wrong reason
(filed upstream). This rule runs the pinned toolchain's wasm-tools against the HOST
PROFILE — the wasm-tools defaults plus component-model async (what the
p3 components use), minus the proposals wohl's hosts do not run (gc,
exceptions, threads): a component is only valid if OUR hosts can run
it, not merely valid under some proposal. It fails the BUILD on an
invalid component, so plain `bazel build //:all` carries the check with
no workflow change. wohl#140 is the incident: components that
wasm-tools rejects shipped green because nothing validated them.
"""

load("@rules_wasm_component//providers:providers.bzl", "WasmComponentInfo")

def _validate_component_impl(ctx):
    toolchain = ctx.toolchains["@rules_wasm_component//toolchains:wasm_tools_toolchain_type"]
    wasm_tools = toolchain.wasm_tools
    wasm_file = ctx.attr.component[WasmComponentInfo].wasm_file
    marker = ctx.actions.declare_file(ctx.label.name + ".validated")
    ctx.actions.run_shell(
        tools = [wasm_tools],
        inputs = [wasm_file],
        outputs = [marker],
        arguments = [wasm_tools.path, wasm_file.path, marker.path],
        command = '"$1" validate "--features=-gc,-exceptions,-threads,-shared-everything-threads,cm-async" "$2" && : > "$3"',
        mnemonic = "WohlValidateComponent",
        progress_message = "Validating component %{label} (wasm-tools, host profile)",
    )
    return [DefaultInfo(files = depset([marker]))]

validate_component = rule(
    implementation = _validate_component_impl,
    attrs = {
        "component": attr.label(
            providers = [WasmComponentInfo],
            mandatory = True,
            doc = "The wasm component whose binary must validate under the host feature profile",
        ),
    },
    toolchains = ["@rules_wasm_component//toolchains:wasm_tools_toolchain_type"],
    doc = "Fails the build when the component does not validate under the full feature set.",
)
