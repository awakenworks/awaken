# Authority-store-isolated execution service. The image contains no management
# CLI, database client, migration entrypoint, or Control sealing material.
FROM ubuntu:24.04@sha256:33ceb71981b602c1a7443a53469e4dba065f7503eab3078a2d7a57a2ab987517

RUN apt-get update \
    && apt-get install -y --no-install-recommends bubblewrap ca-certificates libssl3 python3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -u 10001 -m worker \
    && mkdir -p /var/lib/awaken /workspace /outputs \
    && chown -R worker:worker /var/lib/awaken /workspace /outputs

ARG BIN=awaken-worker
COPY --chmod=0755 ${BIN} /usr/local/bin/awaken-worker

USER 10001
WORKDIR /workspace
ENTRYPOINT ["/usr/local/bin/awaken-worker"]
