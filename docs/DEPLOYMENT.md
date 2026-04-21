# Deployment

Two storage backends are available, selected at compile time. Choose one based on where you're deploying:

| Backend | Build flag | Prebuilt image | Best for |
|---|---|---|---|
| GCS (default) | `--features storage-gcs` | `ghcr.io/peterw22/badwater:gcs-0.09` | Google Cloud Run, GCE VMs |
| S3-compatible | `--features storage-s3` | `ghcr.io/peterw22/badwater:s3-0.09` | Any VPS, bare metal, non-GCP cloud |

Prebuilt images are published to GitHub Container Registry and can be pulled directly — no local build required:

```sh
docker pull ghcr.io/peterw22/badwater:gcs-0.09
docker pull ghcr.io/peterw22/badwater:s3-0.09
```

---

## Method 1 — Google Cloud (Cloud Run or GCE VM)

The GCS backend authenticates by calling the GCE metadata server at `http://metadata.google.internal`. This means **no credentials in environment variables or secrets** — you just attach a service account to your Cloud Run service or VM instance and the runtime picks up a token automatically.

### 1. Create a service account with storage read access

```sh
gcloud iam service-accounts create badwater-runtime \
  --display-name="Badwater runtime"

# Grant read-only access to your bucket
gcloud storage buckets add-iam-policy-binding gs://YOUR_BUCKET \
  --member="serviceAccount:badwater-runtime@YOUR_PROJECT.iam.gserviceaccount.com" \
  --role="roles/storage.objectViewer"
```

The service account needs `roles/storage.objectViewer` on the bucket only — no broader permissions.

### 2. Build the image (GCS backend is the default)

```sh
docker build -t badwater .
# or explicitly:
docker build -t badwater . --build-arg STORAGE=storage-gcs
```

### 3a. Deploy to Cloud Run

```sh
gcloud run deploy badwater \
  --image YOUR_REGION-docker.pkg.dev/YOUR_PROJECT/YOUR_REPO/badwater \
  --region us-west1 \
  --service-account badwater-runtime@YOUR_PROJECT.iam.gserviceaccount.com \
  --set-env-vars GCS_BUCKET=YOUR_BUCKET \
  --port 8080 \
  --execution-environment gen2 \
  --min-instances 0
```

`--execution-environment gen2` is required — bubblewrap needs Linux user namespaces which are only available in Cloud Run Gen2.

The GCS plugin only needs the bucket name. It calls `http://metadata.google.internal/...` directly to get a short-lived OAuth2 token, caches it with a 10-minute safety margin before expiry, and refreshes transparently. No project ID or other GCP config required.

### 3b. Deploy to a GCE VM

Attach the service account when creating the VM:

```sh
gcloud compute instances create badwater-vm \
  --service-account=badwater-runtime@YOUR_PROJECT.iam.gserviceaccount.com \
  --scopes=https://www.googleapis.com/auth/devstorage.read_only \
  --machine-type=e2-medium \
  --zone=us-west1-a
```

Then run the container on the VM. No additional credential setup needed — the metadata service is available at the same address on all GCE instances.

```sh
docker run -d \
  -e GCS_BUCKET=YOUR_BUCKET \
  -p 8080:8080 \
  --privileged \
  badwater
```

`--privileged` is needed when running inside Docker on a GCE VM. On Cloud Run Gen2 it is not needed.

---

## Method 2 — S3-compatible (deploy anywhere)

The S3 backend uses AWS SigV4 request signing. It works with any S3-compatible provider — Cloudflare R2, MinIO, Wasabi, DigitalOcean Spaces, or AWS S3 itself. The signing is implemented in pure Rust with no AWS SDK dependency.

### 1. Build the image with the S3 backend

```sh
docker build -t badwater . --build-arg STORAGE=storage-s3
```

### 2. Create a bucket and credentials

Pick your provider and create a bucket and an API key pair with read access to that bucket. The dispatcher only ever reads objects — it never writes.

**Cloudflare R2** (recommended for global edge latency):
- Create a bucket in the R2 dashboard
- Generate an API token with `Object Read` permission
- Note your account ID from the R2 dashboard URL

**AWS S3**:
- Create a bucket
- Create an IAM user with `s3:GetObject` on `arn:aws:s3:::YOUR_BUCKET/*`
- Generate an access key

**MinIO** (self-hosted):
- Create a bucket and an access key with read policy via the MinIO console or `mc`

### 3. Run with credentials as environment variables

**Cloudflare R2** (recommended — global CDN, generous free tier):

```sh
sudo docker run -d \
  --name badwater \
  --restart unless-stopped \
  -e AWS_ACCESS_KEY_ID=your_r2_token_id \
  -e AWS_SECRET_ACCESS_KEY=your_r2_token_secret \
  -e S3_BASE_URL=https://YOUR_ACCOUNT_ID.r2.cloudflarestorage.com \
  -e S3_BUCKET=your-bucket-name \
  -e S3_REGION=auto \
  -p 127.0.0.1:8080:8080 \
  --privileged \
  ghcr.io/peterw22/badwater:s3-0.09
```

**AWS S3**:

```sh
sudo docker run -d \
  --name badwater \
  --restart unless-stopped \
  -e AWS_ACCESS_KEY_ID=your_access_key_id \
  -e AWS_SECRET_ACCESS_KEY=your_secret_access_key \
  -e S3_BASE_URL=https://s3.us-east-1.amazonaws.com \
  -e S3_BUCKET=your-bucket-name \
  -e S3_REGION=us-east-1 \
  -p 127.0.0.1:8080:8080 \
  --privileged \
  ghcr.io/peterw22/badwater:s3-0.09
```

**MinIO** (self-hosted):

```sh
sudo docker run -d \
  --name badwater \
  --restart unless-stopped \
  -e AWS_ACCESS_KEY_ID=your_minio_access_key \
  -e AWS_SECRET_ACCESS_KEY=your_minio_secret_key \
  -e S3_BASE_URL=https://minio.your-domain.com \
  -e S3_BUCKET=your-bucket-name \
  -e S3_REGION=us-east-1 \
  -p 127.0.0.1:8080:8080 \
  --privileged \
  ghcr.io/peterw22/badwater:s3-0.09
```

Note `-p 127.0.0.1:8080:8080` — this binds the port to localhost only. The dispatcher is not directly exposed to the internet; a reverse proxy or Cloudflare Tunnel sits in front.

### Deploying on a VPS (OVH, Hetzner, DigitalOcean, etc.)

The recommended setup is to run the container behind a Cloudflare Tunnel, which handles TLS termination and gives you a public HTTPS endpoint without opening any ports on the VPS firewall.

```sh
# 1. Run badwater bound to localhost only (see command above)

# 2. Point cloudflared at it
# https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/
cloudflared tunnel route dns <TUNNEL_NAME> your-subdomain.your-domain.com
cloudflared tunnel run --url http://localhost:8080 <TUNNEL_NAME>
```

This is how the live demo at `us-west.badwater.app` is deployed — an OVH VPS running the container with Cloudflare R2 as the bucket, fronted by a Cloudflare Tunnel. No ports open on the VPS.

---

## Uploading WASM functions to the bucket

Once deployed, upload `.cwasm` files to your bucket. The key name becomes the tenant ID in the URL.

```sh
# GCS
gcloud storage cp my_function.cwasm gs://YOUR_BUCKET/my_function.cwasm

# AWS S3
aws s3 cp my_function.cwasm s3://YOUR_BUCKET/my_function.cwasm

# Cloudflare R2 (via wrangler)
wrangler r2 object put YOUR_BUCKET/my_function.cwasm --file my_function.cwasm

# Any S3-compatible provider via mc (MinIO client)
mc cp my_function.cwasm myminio/YOUR_BUCKET/my_function.cwasm
```

Invoke it:

```sh
curl https://your-host/invoke/my_function.cwasm
```

The object key in the bucket must match the path segment after `/invoke/` exactly.

---

## Environment variable reference

| Variable | Backend | Default | Description |
|---|---|---|---|
| `GCS_BUCKET` | GCS | `badwater` | GCS bucket name |
| `AWS_ACCESS_KEY_ID` | S3 | — | S3 access key ID |
| `AWS_SECRET_ACCESS_KEY` | S3 | — | S3 secret access key |
| `S3_BUCKET` | S3 | `badwater` | S3 bucket name |
| `S3_BASE_URL` | S3 | `https://s3.amazonaws.com` | S3-compatible endpoint, no trailing slash |
| `S3_REGION` | S3 | `us-east-1` | Region for SigV4 signing (`auto` for R2) |
| `RUST_LOG` | both | `info` | Log level (`debug`, `badwater_dispatcher=trace`, etc.) |

---

## `--privileged` note

bubblewrap requires Linux user namespaces to set up the sandbox. When running inside Docker:

- **Cloud Run Gen2**: not needed — Cloud Run gives the container sufficient capabilities natively
- **GCE VM / VPS / bare metal (Docker)**: `--privileged` required
- **Podman rootless**: works without `--privileged` if `kernel.unprivileged_userns_clone=1` is set
- **Bare metal (no Docker)**: not needed — the binary runs directly as root or with `CAP_SYS_ADMIN`
