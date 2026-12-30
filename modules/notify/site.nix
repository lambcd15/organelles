{ config, lib, ... }:

{
  options.site.notify.email = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = let relay = config.site.mail.relay; in
      if relay == null then null else if relay.from != null then relay.from else relay.username;
    defaultText = lib.literalMD "the account the mail relay signs in as";
    description = "Who a server's own mail, such as its drive reports, goes to; null sends none, unless the relay's account is a secret, which then gets it";
  };
  config.site.secrets.notify-email = {
    kind = "credential";
    description = "The address a server's own mail, such as its alerts, goes to, in place of site.notify.email";
    optional = true;
    units = [ "notify" ];
  };
}
