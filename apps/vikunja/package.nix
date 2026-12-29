{ vikunja, vikunja-assets }:

vikunja.overrideAttrs (_: old: {
  frontend = old.frontend.overrideAttrs (frontend: {
    postPatch = frontend.postPatch + ''
      cp -f ${vikunja-assets}/frontend/* src/assets
      substituteInPlace src/styles/custom-properties/colors.scss \
        --replace-fail "--primary-h: 217deg" "--primary-h: 146deg" \
        --replace-fail "--primary-s: 98%" "--primary-s: 56%" \
        --replace-fail "--primary-l: 53%" "--primary-l: 37%" \
        --replace-fail "--primary-l: 58%" "--primary-l: 42%"
      substituteInPlace index.html vite.config.ts --replace-fail "1973ff" "239a58"
    '';
    doCheck = false;
  });
  doCheck = false;
})
