# Configuration

This page lists every command-line flag, every `STREAMBOT_` environment variable, the files on disk, the ports, and the defaults. The install walk is in [Getting started](getting-started.md). Docker run commands are in [Docker](docker.md). HTTP routes are in [HTTP API](http-api.md). Encryption and the dashboard token are in [Security](security.md).

Stream Bot reads configuration at startup. It does not write a config file. You restart the process to change a flag or an environment variable.

A flag overrides the environment variable for the same setting. You can repeat a flag. The last value wins, except `--dest`, which adds another destination each time you pass it.

`--help` and `-h` print usage and exit 2. A bad argument prints `streambot: ` plus the error, then the usage line, and exits 2. A failure while binding or opening the data directory prints `streambot: ` plus the error and exits 1.

## CLI flags

### --listen

The RTMP ingest address, as `host:port` or `[ipv6]:port`. The default is `127.0.0.1:1935`. The environment variable is `STREAMBOT_LISTEN`.

`127.0.0.1` and `::1` are loopback. A loopback address starts with or without an ingest key. `0.0.0.0`, `::`, and any other address require `--ingest-key` or `STREAMBOT_INGEST_KEY`. For `0.0.0.0:1935` with no key the process prints `refusing to bind ingest on 0.0.0.0:1935: a non-loopback address requires --ingest-key or STREAMBOT_INGEST_KEY` and exits 2.

A publisher on this machine uses `rtmp://127.0.0.1:1935/live`. The stream name is the ingest key when one is set. Any application name is accepted. A second publisher is rejected until the first one disconnects.

A missing value prints `missing value for --listen`. A value that is not a socket address prints `bad listen address` and the value.

### --ingest-key

The stream name a publisher must send. The environment variable is `STREAMBOT_INGEST_KEY`.

You pass one string. Stream Bot trims whitespace from both ends. An empty string after trimming counts as no key. This flag replaces the environment variable.

On a loopback `--listen` address the key is optional. When it is set, a publish whose stream name does not match is rejected with `NetStream.Publish.BadName` and the description `stream key rejected`. The process logs `streambot: ingest publish rejected`. That line does not include the stream name. The connect log is `streambot: ingest connect` and does not include the application name. On any other address, startup exits 2 when the key is missing. The error is the sentence under `--listen`.

A missing value prints `missing value for --ingest-key`.

OBS on the same machine, with no key set, can use stream key `live`. When you set this key, put that same value in the OBS stream key field.

### --http

The dashboard address, as `host:port` or `[ipv6]:port`. The default is `127.0.0.1:8080`. The environment variable is `STREAMBOT_HTTP`.

You open the dashboard at `http://` plus that address. `127.0.0.1` and `::1` are loopback. `0.0.0.0`, `::`, and any other address require a dashboard token. An empty token counts as no token. For `0.0.0.0:8080` the process prints `refusing to bind the dashboard on 0.0.0.0:8080: a non-loopback address requires --dashboard-token or STREAMBOT_DASHBOARD_TOKEN` and exits 2. Other addresses are named in that same sentence.

The browser `Host` header has to name an allowed host. Built-in names and `STREAMBOT_ALLOWED_HOSTS` are described under that variable. A name that is not allowed gets 421 and the body `unrecognized host`.

A missing value prints `missing value for --http`. A value that is not a socket address prints `bad dashboard address` and the value.

### --dashboard-token

The secret for `/api/` routes. The environment variable is `STREAMBOT_DASHBOARD_TOKEN`.

You pass one string. Stream Bot trims whitespace from both ends. An empty string after trimming counts as no token. This flag replaces the environment variable.

The page at `/` loads without the token. API routes do not. Send `Authorization: Bearer` plus the token. Details are in [Security](security.md) and [HTTP API](http-api.md).

A missing value prints `missing value for --dashboard-token`.

### --data-dir

The directory that holds `master.key` and `destinations.json`. The environment variable is `STREAMBOT_DATA_DIR`. This flag replaces the environment variable.

When you omit the flag and the variable, Stream Bot uses the `streambot` folder in the user data directory from the `dirs` 7.0.0 crate:

| System | Directory |
| --- | --- |
| Linux | `$XDG_DATA_HOME/streambot` when `XDG_DATA_HOME` is an absolute path. Otherwise `$HOME/.local/share/streambot`. |
| macOS | `$HOME/Library/Application Support/streambot` |
| Windows | `{FOLDERID_RoamingAppData}\streambot`, for example `C:\Users\Alice\AppData\Roaming\streambot` |
| Docker image | `/data`, because the image sets `STREAMBOT_DATA_DIR` |

If that directory cannot be chosen, startup prints `could not find a user data directory; pass --data-dir or set STREAMBOT_DATA_DIR` and exits 2.

A missing value prints `missing value for --data-dir`.

### --dest

One unsaved destination. Repeat the flag for another. Two forms are accepted.

Use `name=url`. `name` is letters, digits, `-`, or `_`. `url` is `rtmp://` or `rtmps://`, then `host[:port]/app`. The default port is 1935 for `rtmp` and 443 for `rtmps`. The stream key is not in the URL. Stream Bot reads it from an environment variable. Build that name from `STREAMBOT_DEST`, then `_`, then `name` in uppercase with `-` turned into `_`, then `_KEY`. A missing variable prints `Set`, the variable name, and `to the stream key`. An empty key is rejected.

A key that contains a comma belongs in that variable. `STREAMBOT_DEST` is split on commas, so a key inside the list is split too.

The older form is `rtmp://host[:port]/app/key` or the same shape with `rtmps://`. The first path segment is the application. The rest is the stream key, and it may contain slashes. A query string is discarded. Stream Bot names these destinations `dest-1`, `dest-2`, and so on. The first time a process sees this form, it prints one warning that other local users can read the key.

Stream Bot does not write these destinations to the data directory. `GET /api/destinations` and `GET /api/status` list saved destinations only. Numeric ids start at 1, which is the same id space as saved destinations.

A server URL with `user:password@`, a space, a control character, an empty host, or a scheme other than `rtmp` or `rtmps` is rejected. The error does not include the userinfo or the key.

When you pass `--dest` at least once, `STREAMBOT_DEST` is ignored. A missing value prints `missing value for --dest`.

### --help

Prints usage and exits 2. `-h` does the same thing.

```text
streambot: show usage
usage: streambot [--listen 127.0.0.1:1935] [--ingest-key KEY] [--http 127.0.0.1:8080] [--dashboard-token TOKEN] [--data-dir DIR] [--dest name=rtmp://host:1935/app ...]
```

An unknown argument prints `unknown argument` and the argument, then the same usage line, and exits 2.

### -h

Same as `--help`.

## Environment variables

Each variable below is read from the process environment. A matching flag wins, where a flag exists. `STREAMBOT_ALLOWED_HOSTS`, `STREAMBOT_WHIP_UDP`, `STREAMBOT_WHIP_IP`, and `STREAMBOT_TLS_CA` have no flag.

### STREAMBOT_LISTEN

Same as `--listen`. The default when unset is `127.0.0.1:1935`. The Docker image sets `0.0.0.0:1935`, so the image requires `STREAMBOT_INGEST_KEY`.

### STREAMBOT_INGEST_KEY

Same as `--ingest-key`. Unset means no ingest key. A value that is empty or only whitespace means no key. The Docker image does not set this variable. The process exits if the image bind is left on `0.0.0.0:1935` and this variable is empty.

When this key is set, `/api/status` and `/api/events` set `listen.key_required` to true and omit `listen.key`. `GET /api/ingest-key` returns the key only when the TCP peer is a loopback address. When the key is unset, `listen.key` is `live`.

### STREAMBOT_HTTP

Same as `--http`. The default when unset is `127.0.0.1:8080`. The Docker image sets `0.0.0.0:8080`, so the image requires `STREAMBOT_DASHBOARD_TOKEN`.

### STREAMBOT_DASHBOARD_TOKEN

Same as `--dashboard-token`. Unset means no token. A value that is empty or only whitespace means no token. The Docker image does not set this variable. The process exits if the image bind is left on `0.0.0.0:8080` and this variable is empty.

### STREAMBOT_ALLOWED_HOSTS

Extra names the dashboard accepts in the `Host` header. There is no flag. Unset or empty adds no names. The Docker image does not set this variable.

Stream Bot splits the value on commas, trims each entry, and drops empty entries. An entry is a hostname, an IPv4 address, or an IPv6 address in brackets. Add `:port` or `]:port` to allow that host only on that port. Without a port, the entry is allowed on the bound dashboard port.

`localhost`, `127.0.0.1`, and `[::1]` are always allowed, on any port. The bound address is allowed on the bound port. Every other `Host` is rejected with 421 and the plain body `unrecognized host`. The check runs on every route, including `/`, `/assets/{*path}`, `/api/events`, and `/api/whip`.

A bad entry aborts startup with `bad STREAMBOT_ALLOWED_HOSTS` and the entry, and exit 1. Comparison ignores ASCII case.

The Docker image binds `0.0.0.0:8080`. Opening the published port as `http://127.0.0.1:8080` or `http://localhost:8080` works without this variable, because those names are built in. That still holds when Docker publishes a different host port: the `Host` header carries the host port, and the three loopback names match any port. A LAN name is not built in. Set this variable to the name the browser uses, for example `streambox.local` when that name uses the dashboard port, or `streambox.local:9090` when the published port is 9090. A machine address such as `192.168.1.10` is the same kind of entry. `0.0.0.0` in the bind address is not the name a browser sends.

### STREAMBOT_DATA_DIR

Same as `--data-dir`. The Docker image sets `/data`.

### STREAMBOT_DEST

A comma-separated list of destinations. Each entry uses the same two forms as `--dest`. Stream Bot trims each entry and drops empty entries. Any `--dest` flag ignores this variable. An empty list, or a value that is only commas, adds no destinations.

These destinations are not saved. A key inside an `rtmp://` or `rtmps://` entry is part of the process environment. Use `name=url` and put the key in the variable described under `--dest`.

### STREAMBOT_WHIP_UDP

The UDP address for a browser source, as `host:port` or `[ipv6]:port`. Stream Bot trims whitespace. Unset or empty binds `0.0.0.0` on an ephemeral port. The Docker image sets `0.0.0.0:5004`.

A value that is not a socket address aborts startup with `bad STREAMBOT_WHIP_UDP` and the value, and exit 1. The bound address is printed as `whip udp` and the socket.

### STREAMBOT_WHIP_IP

The address placed in the ICE candidate when you set it. Stream Bot trims whitespace. Unset or empty means the dashboard `Host` header is used. A loopback page also advertises the machine's other interfaces, up to eight addresses. A non-loopback `Host` that is already an IP is used alone.

Set this when the browser reaches Stream Bot through an address that is not the `Host` header. The value is one IP address, not a port. A bad value aborts startup with `bad STREAMBOT_WHIP_IP` and the value, and exit 1. The Docker image does not set this variable.

### STREAMBOT_TLS_CA

A PEM file of extra CA certificates for RTMPS. Unset or empty means the public roots only. The public roots from `webpki-roots` are always loaded. Certificate checks stay on. There is no setting that turns them off.

Stream Bot reads the file at startup and keeps that result until you restart the process. A missing file, a file with no certificates, or a certificate that cannot be added aborts startup with `bad STREAMBOT_TLS_CA` and exit 1. The CA bundle in the Docker image is not the store this variable selects.

## Ports

| Port | What binds it | Default |
| --- | --- | --- |
| 1935 | RTMP ingest | `127.0.0.1:1935`, from `--listen` |
| 8080 | Dashboard HTTP | `127.0.0.1:8080`, from `--http` |
| ephemeral | Browser UDP | `0.0.0.0:0`, from `STREAMBOT_WHIP_UDP` |
| 5004/udp | Browser UDP in the Docker image | `0.0.0.0:5004` |
| 1935 | Outbound RTMP when the destination URL omits a port | filled in on save |
| 443 | Outbound RTMPS when the destination URL omits a port | filled in on save |

On startup the process prints three lines. Each line ends with the bound socket, including a port the kernel chose when you used port 0:

```text
listening 127.0.0.1:1935
dashboard http://127.0.0.1:8080
whip udp 0.0.0.0:43070
```

The first two lines use your `--listen` and `--http` values when those ports were free. The UDP port changes every start unless `STREAMBOT_WHIP_UDP` fixes it.

## Files

Stream Bot creates the directory on first use and writes `master.key` then. `destinations.json` is created on the first saved change. Until that change, the directory holds `master.key` only.

| File | Contents |
| --- | --- |
| `master.key` | 32 raw bytes. This is the master key. It is not a passphrase and it is not base64. |
| `destinations.json` | Saved destinations. Stream keys in this file are ciphertext. New files are version `2`. A version `1` file is rewritten as version `2` when it opens. |

On Unix it sets `master.key` to mode 0600 when it creates the file and again each time the store opens. It sets `destinations.json` to mode 0600 each time it writes the file. It does not set a private mode on the directory itself.

On Windows those mode bits are not applied. The files keep the access list of the user who created them.

`--dest` and `STREAMBOT_DEST` are not written here.

If `destinations.json` exists and `master.key` is missing, startup stops. Stream Bot does not create a new master key in that case. If `master.key` is not 32 bytes, startup stops. If every saved stream key fails authentication, startup stops and the file is left as it is. If one version `2` row fails authentication and another row succeeds, Stream Bot skips the failed row, loads the rest, and leaves the file as it is. A version `1` row that decrypts but has an empty key, a control character in the name, or a server URL Stream Bot will not dial is skipped. That file is then rewritten as version `2` without the skipped row. A version `1` file with any failed tag check is not rewritten.

The on-disk object has `version`, `next_id`, and `destinations`. Each destination has `id`, `name`, `url`, `enabled`, `nonce`, and `ciphertext`. `name`, `url`, and `enabled` are plaintext. The scheme is in [Security](security.md).

## Docker image defaults

The image sets these variables and does not set the others:

| Variable | Value in the image |
| --- | --- |
| `STREAMBOT_LISTEN` | `0.0.0.0:1935` |
| `STREAMBOT_HTTP` | `0.0.0.0:8080` |
| `STREAMBOT_WHIP_UDP` | `0.0.0.0:5004` |
| `STREAMBOT_DATA_DIR` | `/data` |

The image does not set `STREAMBOT_DASHBOARD_TOKEN` or `STREAMBOT_INGEST_KEY`. Both are required, because those sockets bind on `0.0.0.0`.

The process runs as uid 65532 and gid 65532. `/data` is the volume. A directory you bind-mount has to be writable by that user. Run commands are in [Docker](docker.md).

Build the binary and print usage:

```bash
cargo build --release
./target/release/streambot --help
```

Start on loopback with an explicit data directory:

```bash
./target/release/streambot \
  --listen 127.0.0.1:1935 \
  --http 127.0.0.1:8080 \
  --data-dir /tmp/streambot-data
```
