let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINvpJxlh9+cEwS/xGtRK73VFMAgRIPLhO5aYmURazx38"; # tests/key.pub
in { admin = key; hosts = { alpha = key; beta = key; gamma = key; }; }
