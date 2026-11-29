# HTTPS

`./install.sh --hostname app.example.com --https-port 8443`
configures a fixed HTTPS redirect authority. `--hostname` accepts a DNS name or
IPv4 address, not a URL; the default is `localhost`. Direct Compose operators
set `PIPING_PUBLIC_HOST` and `PIPING_HTTPS_PORT` in their environment. Redirects
never use the request's Host header. Port 443 is omitted from the redirect.

The fresh installer uses host OpenSSL to create a self-signed certificate for
the configured hostname. Browsers do not trust it automatically. To use a
trusted certificate, install the certificate chain at
`docker/nginx/ssl/fullchain.pem` and its unencrypted private key at
`docker/nginx/ssl/privkey.pem` in the stack directory. Keep the private key
private. Test and reload nginx with `docker compose exec nginx nginx -t` and
`docker compose exec nginx nginx -s reload`. Keep both files on app updates.

Stock nginx does not install packages or generate certificates. Its entrypoint
requires both files and runs `nginx -t` before startup. Its Compose healthcheck
requests `/health` over TLS; it accepts self-signed certificates but requires a
successful handshake and HTTP response. Installer deployment waits up to 180
seconds for Compose readiness before reporting success. Edge readiness does
not assert backend database readiness.

Check HTTPS on the configured host and `/api/v1/ready` for backend readiness.
