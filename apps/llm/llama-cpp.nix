{ lib, llama-cpp, fetchurl, runCommand, ... }:

# llama.cpp downloads the Shaderc sources it pins mid-build, which the sandbox
# forbids, so they are fetched here from the same manifest. Drop this once
# https://github.com/NixOS/nixpkgs/pull/605331 lands. Only Vulkan builds use them.

let
  archives = lib.mapAttrs (_: source: fetchurl source)
    (lib.importJSON "${llama-cpp.src}/ggml/src/ggml-vulkan/cmake/shaderc/sources.json"); # read at evaluation, fetching src
  shaderc-sources = runCommand "llama-cpp-shaderc-sources" { } (''
    mkdir $out
    tar -xzf ${archives.shaderc} --strip-components=1 -C $out
  '' + lib.concatMapStrings (name: ''
    mkdir -p $out/third_party/${name}
    tar -xzf ${archives.${name}} --strip-components=1 -C $out/third_party/${name}
  '') (lib.attrNames (removeAttrs archives [ "shaderc" ])));
in
llama-cpp.overrideAttrs (old: {
  cmakeFlags = old.cmakeFlags ++ [ (lib.cmakeFeature "GGML_VULKAN_SHADERC_SOURCE_DIR" "${shaderc-sources}") ];
})
