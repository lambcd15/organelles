{
  lib,
  buildHomeAssistantComponent,
  fetchFromGitHub,
  home-assistant
}:

buildHomeAssistantComponent rec {
  owner = "bremor";
  domain = "bureau_of_meteorology";
  version = "2.6.0";

  src = fetchFromGitHub {
    inherit owner;
    repo = "bureau_of_meteorology";
    tag = "v${version}";
    hash = "sha256-I1lbZBuErDyraz4/GzGEuNykknBJKzSK0qm4CGwBuCw=";
  };

  dependencies = with home-assistant.python3Packages; [ iso8601 ];

  meta = with lib; {
    changelog = "https://github.com/bremor/bureau_of_meteorology/releases/tag/v${version}";
    description = "Custom component for retrieving weather information from the Bureau of Meteorology.";
    homepage = "https://github.com/bremor/bureau_of_meteorology";
    license = licenses.mit;
  };
}
