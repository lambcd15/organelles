{ lib, python3Packages, fetchFromGitHub }:

python3Packages.buildPythonApplication {
  pname = "aoostar-lcd-cards";
  version = "0.1.0";
  pyproject = true;

  src = fetchFromGitHub {
    owner = "phyrexia";
    repo = "aoostar-lcd-cards";
    rev = "77033d8f767660ccffe3aee6ad6e9e17236a1f40";
    hash = "sha256-9VVZe1mIFAKK3e+rqFsGDr/AdwwWAfwB//38aDpkIYo=";
  };

  # A test that starts a second Python replaces the path Nix gives it its libraries by
  postPatch = ''
    substituteInPlace tests/test_runtime.py \
      --replace-fail 'PYTHONPATH=str(ROOT / "src")' \
        'PYTHONPATH=os.pathsep.join([str(ROOT / "src"), os.environ.get("PYTHONPATH", "")])'
  '';

  build-system = [ python3Packages.setuptools ];
  dependencies = with python3Packages; [ pillow pyyaml psutil ];
  nativeCheckInputs = [ python3Packages.pytestCheckHook ];

  meta = {
    description = "Rotating pages for the AOOSTAR front screen";
    homepage = "https://github.com/phyrexia/aoostar-lcd-cards";
    license = lib.licenses.mit;
    mainProgram = "aoostar-lcd";
  };
}
