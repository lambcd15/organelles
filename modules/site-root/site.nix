{ lib, ... }:

{
  options.site.home = {
    tagline = lib.mkOption {
      type = lib.types.str;
      default = "A home for various services.";
      description = "What the site is, in a sentence or two of HTML, under the home page's logo";
    };
    welcome = lib.mkOption {
      type = lib.types.path;
      default = ./welcome.html;
      defaultText = lib.literalMD "an invitation to sign in";
      description = ''
        The home page's body for visitors not signed in, as HTML. In it and
        `text`, $DOMAIN and $ACCENT are the site's, and an enabled app has
        $<APP>_URL and $<APP>_SUBDOMAIN, as in $FORGEJO_URL.
      '';
    };
    text = lib.mkOption {
      type = lib.types.path;
      default = ./index.txt;
      defaultText = lib.literalMD "the tagline and the apps running";
      description = "The home page as plain text, for curl and the like; $APPS_TEXT lists the apps";
    };
  };
}
