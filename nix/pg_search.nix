{
  self,
  buildPgrxExtension,
  callPackage,
  cargo-pgrx,
  fetchurl,
  lib,
  lld,
  llvmPackages,
  nix-update-script,
  pkg-config,
  openblas,
  stdenv,
  postgresql,
  writeShellScriptBin,
}:

let
  # Attribute set representing the Cargo.toml file in the root
  rootCargoToml = builtins.fromTOML (builtins.readFile ../Cargo.toml);

  cargoPackages = (builtins.fromTOML (builtins.readFile ../Cargo.lock)).package;
  linderaVersion = (builtins.head (builtins.filter (p: p.name == "lindera") cargoPackages)).version;

  # Lindera keys its dictionary cache by crate and dictionary format version.
  linderaCacheKey = "${linderaVersion}-fmt3";

  linderaWebsite = "https://lindera.dev";

  # pg_search's tokenizer uses several language dictionaries used by the Lindera crate
  dictionaries = {
    # https://github.com/lindera/lindera/blob/v7.2.0/lindera-ko-dic/build.rs
    lindera-ko-dic = rec {
      language = "Korean";
      filename = "mecab-ko-dic-2.1.1-20180720.tar.gz";
      source = fetchurl {
        url = "https://bitbucket.org/eunjeon/mecab-ko-dic/downloads/${filename}";
        hash = "sha256-/WLT1tj6hRRVKAZfq61NfLIPayIB5xvkCBpOlwGlszA=";
      };
    };

    # https://github.com/lindera/lindera/blob/v7.2.0/lindera-cc-cedict/build.rs
    lindera-cc-cedict = rec {
      language = "Chinese";
      filename = "CC-CEDICT-MeCab-0.1.0-20261021.tar.gz";
      source = fetchurl {
        url = "${linderaWebsite}/${filename}";
        hash = "sha256-grp5b8l7ZsrpeVeFWlg/3tB2+c2+CtDJl/gpP+G9en8=";
      };
    };

    # https://github.com/lindera/lindera/blob/v7.2.0/lindera-ipadic/build.rs
    lindera-ipadic = rec {
      language = "Japanese";
      filename = "mecab-ipadic-2.7.0-20250920.tar.gz";
      source = fetchurl {
        url = "${linderaWebsite}/${filename}";
        hash = "sha256-p7qfZF/+cJTlauHEqB0QDfj7seKLvheSYi6XKOFi2z0=";
      };
    };
  };
in
assert cargo-pgrx.version == lib.removePrefix "=" rootCargoToml.workspace.dependencies.pgrx;
buildPgrxExtension (finalAttrs: {
  pname = "pg_search";
  version = rootCargoToml.workspace.package.version;
  src = self;

  cargoDeps = callPackage ./vendor-proptests.nix { } ../Cargo.lock;

  inherit postgresql;
  # The Nix builder also passes cargoPgrxFlags to `stop`, which does not accept
  # packaging flags. Add those only to the package command.
  cargo-pgrx = writeShellScriptBin "cargo-pgrx" ''
    if [ "$1" = pgrx ] && [ "$2" = package ]; then
      set -- "$@" --no-assemble-unreleased --no-distrib-packages
    fi
    exec ${cargo-pgrx}/bin/cargo-pgrx "$@"
  '';

  # Build from the pinned source archives staged below so Lindera can run
  # inside the Nix sandbox without network access.
  preConfigure = ''
    export LINDERA_BUILD_DICTIONARY_FROM_SOURCE=1
    export LINDERA_BUILD_DICTIONARY_CACHE_DIR=$TMPDIR/lindera-cache
    mkdir -p $LINDERA_BUILD_DICTIONARY_CACHE_DIR/${linderaCacheKey}

    ${lib.concatMapStringsSep "\n" (dict: ''
      echo "Copying ${dict.language} dictionary to Lindera cache"
      cp ${dict.source} $LINDERA_BUILD_DICTIONARY_CACHE_DIR/${linderaCacheKey}/${dict.filename}
    '') (lib.attrValues dictionaries)}

    echo "Lindera cache prepared at $LINDERA_BUILD_DICTIONARY_CACHE_DIR"
  '';

  # Use the zstd version bundled with zstd-sys. The compiler environment can
  # set this variable even when libzstd is absent from the pkg-config path.
  preBuild = ''
    unset ZSTD_SYS_USE_PKG_CONFIG
  '';

  cargoPgrxFlags = [
    "--package"
    "pg_search"
  ];

  buildInputs = lib.optionals (!stdenv.hostPlatform.isDarwin) [ openblas ];

  LIBCLANG_PATH = "${llvmPackages.libclang.lib}/lib";
  CLANG_PATH = "${llvmPackages.clang}/bin/clang";

  # Nix injects a deterministic compiler seed. It only affects code generation,
  # so allow it in pgrx 0.20.1's C macro audit without removing it from Clang.
  prePatch = ''
    substituteInPlace "$cargoDepsCopy/pgrx-c-macros-${cargo-pgrx.version}/src/frontend.rs" \
      --replace-fail '&& !is_packaging_codegen_option(argument)' \
        '&& !is_packaging_codegen_option(argument)
            && !argument.starts_with("-frandom-seed=")'
  '';

  # Keep the compiler, libclang and archiver on the same LLVM release.
  nativeBuildInputs = [
    lld
    llvmPackages.clang
    llvmPackages.llvm
    pkg-config
  ];

  # pgrx tests try to install the extension into postgresql nix store
  doCheck = false;

  passthru.updateScript = nix-update-script { };

  meta = {
    description = "Just use Postgres One Postgres for your application data, full-text search, vector retrieval, and aggregations.";
    homepage = "https://paradedb.com";
    changelog = "https://github.com/paradedb/paradedb/releases/tag/${finalAttrs.version}";
    license = lib.licenses.agpl3Only;
    # ../Cargo.toml#L14-L18
    broken = lib.versionOlder postgresql.version "15";
    platforms = postgresql.meta.platforms;
  };
})
