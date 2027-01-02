# Deployment

State as of 2026-12-14. Production runs in a Kubernetes cluster, not on the
single Nebius VM that `deploy/nebius/` describes.

## Where it runs

- Nebius managed Kubernetes cluster `creative-captains`, region `us-central1`,
  project `default-project-us-central1`. The cluster is shared with an
  image-generation service (ComfyUI on a GPU node group that scales from zero).
- Everything that defines the cluster and this app's deployment lives in the
  separate repository `daemon4d-us/content-generative-infra`, checked out next
  to this one at `~/develop/content-generative-infra`. This repository holds
  the application code and Dockerfiles only.
- Namespace `steve`: Deployment `steve` (the backend, port 8080), Deployment
  `landing` (the landing service of `crates/steve-landing`, port 8081) and
  Deployment `frontend` (the dashboard, nginx on port 80). All run on the
  cluster's single always-on CPU node (4 vCPU, 16 GB).
- TLS and routing: one shared Caddy in namespace `edge`, behind a load
  balancer with the reserved IP `204.12.170.107`. The routes are the same as
  in `deploy/nebius/Caddyfile`, plus one: the phone domain goes to the
  backend, except `/demo/*`, which goes to the landing service; the
  dashboard domain goes to the frontend, except `/auth/google/*`, which goes
  to the backend.
- Domains are unchanged: `steve-nb.creativecaptains.com` (Twilio webhooks and
  media streams) and `dashboard-nb.creativecaptains.com`. Their DNS records
  are in Google Cloud DNS, zone `creativecaptains`, project `reply-ai-490216`.
- Firestore, Twilio, ElevenLabs, Deepgram and the LLM endpoint are unchanged.

## How to deploy

From the infra repository:

```bash
infra/k8s/steve.sh build     # builds the three images from this repo's HEAD and pushes them
infra/k8s/steve.sh deploy    # updates secrets and Deployments, waits for the rollout
infra/k8s/steve.sh status    # pods, and a probe of the public endpoints
```

- Images are tagged with this repository's short commit hash, so `build`
  refuses to run with uncommitted changes to tracked files. Commit first.
- Images go to Nebius Container Registry (`cr.us-central1.nebius.cloud`).
- `deploy` reads `.env.prod` in this repository and loads it as the Secret
  `steve-env`; it is the container's whole environment. The Firestore key
  (`steve-assist-*.json` in the repository root) becomes the Secret
  `steve-gcp`, mounted at `/run/secrets/gcp/gcp-sa.json`.
- The landing service gets its own Secret, `steve-landing-env`: only the
  `SMTP_*`, `LEADS_*`, `DEMO_*`, `STEVE_API_TOKEN` and `GCP_PROJECT_ID` lines
  of `.env.prod`. `deploy` refuses to run without `STEVE_API_TOKEN`, the
  organization API token the service opens its calls on the backend with:
  `cargo run --bin steve-eval-token -- --org <org-id> --name landing`, run
  with the production environment. Revoking `api_tokens/landing` in that
  organization turns the demo off.
- The landing service runs as one replica and is recreated, not rolled: its
  limits are in memory. A deploy that changes it ends demo calls in progress
  and resets the limits.
- The landing page itself is Firebase Hosting: `firebase deploy --only
  hosting:pickupofficer` in `landing/`. It talks to the phone domain's
  `/demo/*`, so deploy the cluster first when both change.
- The domains are taken from `.env.prod`: `SERVER_HOST` is the phone domain,
  `DASHBOARD_ORIGIN` the dashboard's. `GOOGLE_OAUTH_CLIENT_ID` and
  `https://<SERVER_HOST>` are baked into the frontend bundle at build time, so
  changing either needs a new `build`.
- A change to `.env.prod` or the key replaces the backend pod on the next
  `deploy`. A backend rollout starts the new pod before stopping the old one,
  but calls in progress on the old pod still end.
- Changing the domains or routes restarts Caddy, which drops every open
  connection, including calls in progress.

## What no longer applies

- `deploy/nebius/redeploy.sh`, `deploy/nebius/docker-compose.yml` and
  `deploy/nebius/Caddyfile` target the VM `steve-assist-nb` (204.12.169.20).
  That VM is stopped. Do not use `redeploy.sh` to deploy.
- The VM cannot simply be started again as a fallback: the region's quota for
  non-GPU VMs is 5 vCPUs, the cluster node uses 4, and the VM needs 4. Nebius
  declined to raise the quota. Going back means scaling the cluster's `system`
  node group to zero first, then starting the VM and pointing DNS at it.
- The charts in `helm/` were written for GKE and are not what is deployed.

## Why it moved

To share one always-on CPU node with the image-generation service, so its
ingress keeps a stable IP while the GPU is paid for only during jobs. The
cutover was on 2026-12-14 with about 10 minutes of downtime.

## Not yet verified

- A real phone call through the new deployment. The checks done were the
  webhook probe (403 for an unsigned request, which is the healthy answer),
  the dashboard returning 200, and Firestore initialising in the backend log.
- The backend's behaviour on SIGTERM during a rollout.
