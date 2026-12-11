{
  lib,
  stdenvNoCC,
  fetchurl,
  unzip,
}:
let
  archives = {
    x86_64-linux = {
      arch = "amd64";
      sha256 = "c020da3e2b9e6ab1484119034bfe4233aa2b1669fc10e2455edded020ccd0510";
    };
    aarch64-linux = {
      arch = "arm64";
      sha256 = "f776c79bfd8ab9c2ddef36a2a2c27b8b44f9cd0ab56f7e6ce1e39e5884a985db";
    };
  };
  archive = archives.${stdenvNoCC.hostPlatform.system};
in
# Match the existing protocol acceptance pin. These are the official release
# ZIP digests from https://releases.hashicorp.com/terraform/1.17.3/terraform_1.17.3_SHA256SUMS.
# Do not strip/rewrite the binary: its exact bytes are attestation authority.
stdenvNoCC.mkDerivation rec {
  pname = "terraform";
  version = "1.17.3";
  src = fetchurl {
    url = "https://releases.hashicorp.com/terraform/${version}/terraform_${version}_linux_${archive.arch}.zip";
    inherit (archive) sha256;
  };
  nativeBuildInputs = [ unzip ];
  dontUnpack = true;
  dontFixup = true;
  installPhase = ''
    runHook preInstall
    unzip "$src"
    install -Dm755 terraform "$out/bin/terraform"
    install -Dm644 LICENSE.txt "$out/share/licenses/terraform/LICENSE.txt"
    runHook postInstall
  '';
  meta = {
    description = "Pinned Terraform CLI for Shaula protocol acceptance";
    homepage = "https://www.terraform.io/";
    license = lib.licenses.bsl11;
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
    mainProgram = "terraform";
    platforms = builtins.attrNames archives;
  };
}
