# Who secrets are encrypted to: the admin, and each host by its SSH host key
{
  admin = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtNKYtIlcqv5KYqZZ6V6FufzdFpwit5aFM24wH4wP8w lambcd@cfd";
  hosts = {
    spitfire = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAFGsUPbC1Q8IkeX6v20NkSDH2Z5ElARf7kErmI54dJl root@spitfire";
  };
}
