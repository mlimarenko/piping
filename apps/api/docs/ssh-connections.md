# SSH connections

In **Connections → Connection configurations**, create an SSH configuration,
choose its target address and credentials, then assign it to inventory targets.
Piping runs the native OpenSSH client on its SSH proxy. Addresses, source network
interfaces and timeouts therefore refer to that proxy, not to the browser.

## Jump hosts

Add saved SSH configurations to the connection route in the order they are
reached. Reordering the list changes the route. An empty list explicitly selects
a direct connection; an unset list can be inherited from a base configuration.

A route supports up to eight distinct jump configurations. Each hop must be
enabled, accessible to the connection owner, and use a bound private key.
Nested routes and password-authenticated hops are not supported. Target and hop
addresses resolve to IP literals. Each endpoint retains its own host-key trust
and key material; trusting the bastion does not trust the destination.
Jump authentication is fixed to public keys in batch mode. Conflicting
authentication options are rejected so a hop cannot prompt for, or receive,
the target's password through its inherited askpass environment.

## OpenSSH settings

The advanced form groups settings by network, authentication, host verification
and cryptography, and remote session. Search accepts native keyword names.
An unset field inherits the base configuration or the runtime default. Resetting
a field removes its local override; it does not copy a displayed default into
the saved configuration.

The authoritative catalog is the authenticated
`GET /api/v1/connection-config/ssh-options` response. It describes each supported
keyword, value kind, choices and bounds. Values are stored as strings:

```json
{
  "host": "{{primary_ip4}}",
  "port": 22,
  "timeout_secs": 15,
  "options": {
    "openssh": {
      "ServerAliveInterval": "30",
      "ServerAliveCountMax": "3",
      "Compression": "yes",
      "RequestTTY": "force"
    }
  }
}
```

This is a parameter fragment; credentials and inventory assignments are
configured separately. Unsupported keywords and invalid values are rejected,
not silently ignored. The installed OpenSSH parser also checks values before
save and launch, including algorithm availability. `timeout_secs` owns
`ConnectTimeout`; it is not duplicated inside `openssh`.
Each jump configuration's explicit timeout applies to that hop. An unset hop
timeout inherits the route timeout. The proxy and Ansible routes share the same
15-second default and 1-300-second bounds.

Transport, authentication and cryptographic settings also apply to jump
configurations and supported Ansible routes. `options.shell` selects the shell
syntax for automation, not the terminal's startup command.

`RemoteCommand` starts a command on the SSH target instead of its login shell.
`RequestTTY` controls that terminal's PTY allocation. These two settings are
rejected for one-shot commands and Ansible routes; file and command sidecars of
an established session reuse its master without executing its startup command
again. Jump configurations reject `RemoteCommand`, `RequestTTY` and `SetEnv`.

`SetEnv` sends explicit remote environment values, subject to the SSH server's
`AcceptEnv` policy. Do not store secrets in it. Client environment expansion
(`${...}`) and client-side `%` tokens are rejected. `SendEnv` is unavailable
because it could disclose the Piping process's environment.

### Managed boundaries

The form is not an arbitrary `ssh_config` upload. Piping owns identity files,
host-key files, control sockets and readiness commands. `ProxyCommand`,
`LocalCommand`, `Include`, `Match`, filesystem/provider paths, `Control*`,
agent/X11 forwarding and raw forwarding directives cannot override those
boundaries. `StrictHostKeyChecking` permits `yes` or `accept-new`, never disabling
an existing host-key pin.

Stored target credentials support a password or a private key. The settings
form does not supply a separate key passphrase, SSH certificate, workstation
agent, hardware token or interactive MFA challenge flow. These are not claimed
as supported OpenSSH features.

## Forward a local TCP port

In a connected SSH session's action menu, choose **Forward port**. In Piping
Desktop, enter the destination host and port as seen from the SSH target.
For a service on that target, use `127.0.0.1`. Leave the local port empty to
allocate an available port, or choose one explicitly. Use the returned
`127.0.0.1:<port>` address in your database, HTTP or other TCP client.

The listener runs on the desktop computer and binds only to loopback. The API
and proxy do not create a public TCP listener. A scoped WebSocket carries
streams through the existing SSH master, including its jump route. The signed
grant fixes the owner, target service and SSH runtime generation; a terminal or
observer ticket cannot authorize forwarding. Live access checks close a tunnel
after authorization is revoked.
Native forwarding handshakes send the grant in the `x-piping-forward-ticket`
header, not in a URL query, so normal request-URL logging does not record it.

Closing the dialog leaves its tunnel running. Use **Stop** to close the listener
and its connections. Ending the SSH session or closing the owning desktop
window also closes the tunnel. A lost master never triggers a fresh direct SSH
connection.

A browser cannot listen for local TCP clients. The web UI explains the Desktop
requirement rather than exposing a port on the Piping server. This feature is
local TCP forwarding, equivalent in purpose to `ssh -L`; it does not provide
remote listeners (`-R`), SOCKS (`-D`), UDP or VPN devices.

### Example: PostgreSQL

If PostgreSQL listens on `127.0.0.1:5432` on the SSH server, enter:

- **Destination host:** `127.0.0.1`
- **Destination port:** `5432`
- **Local port:** `15432`

Connect your database client to `127.0.0.1:15432`. Use your database credentials;
the SSH connection does not grant database access. If the local port is already
in use, choose another one or leave it empty for automatic allocation.

### Example: a web service

If a web service listens on `127.0.0.1:3000` on the SSH server, forward it to local
port `13000`, then open `http://127.0.0.1:13000` on your computer.

Forwarding carries TCP bytes without changing the application protocol. An HTTPS
service still uses HTTPS and requires its own valid certificate. The tunnel does
not terminate TLS or bypass the service's authentication.
