# Tests apps/mail/addressing.nix without a mail server
{ lib, pkgs }:

let
  model = domains: admins: import ../apps/mail/addressing.nix { inherit lib; } {
    domains = lib.mapAttrs (_: domain: {
      users = [ ];
      group = null;
      addresses = [ "{user}@{domain}" ];
      filing = null;
      catch-all = null;
      catch-subdomains = null;
    } // domain) domains;
    inherit admins;
  };
  refuses = domains: admins: let made = model domains admins; in !(builtins.tryEval (builtins.deepSeq made made)).success;
  people = model {
    "example.com" = { users = [ "ben" ]; addresses = [ "{user}@{domain}" "{user}.mail@{domain}" ]; catch-all = "ben"; };
    "example.net" = { group = "friends"; filing = "{location}@{user}.{domain}"; };
    "example.org" = { users = [ "ada" ]; filing = "{location}@{user}.{domain}"; catch-all = "ada"; catch-subdomains = "ada"; };
    "sub.example.org" = { users = [ "ben" ]; catch-all = "ben"; };
  } [ "ada" "carol" ];
  accounts = lib.listToAttrs (map (account: lib.nameValuePair account.login account) people.accounts);
  domains = lib.listToAttrs (map (domain: lib.nameValuePair domain.name domain) people.domains);
  tests = {
    # An account is named after the first domain, alphabetically, that lists the user
    addresses = {
      expr = lib.mapAttrs (_: account: account.addresses) accounts;
      expected = { ada = [ "ada@example.org" ]; ben = [ "ben@example.com" "ben.mail@example.com" "ben@sub.example.org" ]; };
    };
    catches = {
      expr = lib.mapAttrs (_: account: account.catches) accounts;
      expected = {
        ada = { domains = [ "example.org" "ada.example.org" ]; subdomains-of = [ "example.org" ]; };
        ben = { domains = [ "example.com" "sub.example.org" ]; subdomains-of = [ ]; };
      };
    };
    catch-alls = {
      expr = lib.mapAttrs (_: domain: domain.catch-all) domains;
      expected = { "example.com" = "ben@example.com"; "example.net" = null; "example.org" = "ada@example.org"; "sub.example.org" = "ben@example.com"; };
    };
    # A subdomain signs with its parent's key
    signing-domains = {
      expr = lib.attrNames (lib.filterAttrs (_: domain: domain.signs) domains);
      expected = [ "example.com" "example.net" "example.org" ];
    };
    admins = {
      expr = people.admin-accounts;
      expected = [ "ada@example.org" "carol@example.net" ];
    };
    who-may-sign-in = {
      expr = people.sign-in.subjects;
      expected = [ "user:ben" "user:ada" "group:friends" ];
    };
    # An empty subject would match everyone, so stalwart.nix creates no rule
    nobody-may-sign-in = {
      expr = (model { } [ ]).sign-in;
      expected = { account = ''""''; subjects = [ ]; };
    };
    # A group member with the same name as a listed user does not get that user's account
    member-takes-no-listed-address = {
      expr = (model { "example.org" = { users = [ "ada" ]; group = "friends"; }; } [ ]).sign-in.account;
      expected = ''username == "ada" ? "ada@example.org" : "friends" in groups && username.matches("^[a-z0-9][a-z0-9_-]*$") ''
        + ''&& !(username + "@example.org" in ["ada@example.org"]) ? username + "@example.org" : ""'';
    };
    refuses = {
      expr = lib.attrNames (lib.filterAttrs (_: refused: !refused) {
        domain-in-capitals = refuses { "Example.org".users = [ "ada" ]; } [ ];
        shared-address = refuses { "example.org" = { users = [ "ada" ]; addresses = [ "info@{domain}" ]; }; } [ ];
        address-elsewhere = refuses { "example.org" = { users = [ "ada" ]; addresses = [ "{user}@example.com" ]; }; } [ ];
        address-of-two = refuses { "example.org" = { users = [ "ada" "adax" ]; addresses = [ "{user}@{domain}" "{user}x@{domain}" ]; }; } [ ];
        unlisted-catch-all = refuses { "example.org" = { users = [ "ada" ]; catch-all = "ben"; }; } [ ];
        unlisted-admin = refuses { "example.org".users = [ "ada" ]; } [ "ben" ];
      });
      expected = [ ];
    };
  };
in lib.mapAttrs (name: { expr, expected }:
  if expr == expected then pkgs.writeText name ""
  else throw "${name}: ${lib.generators.toPretty { } expr}\nwas to be: ${lib.generators.toPretty { } expected}") tests
