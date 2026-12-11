# The app binary a CI run built, in the shape of the published image, for the examples' smoke tests.
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates libcurl4t64 libssl3t64 libsasl2-2 zlib1g \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir /app && chown 65532:65532 /app
COPY --chmod=755 mq-bridge-app /usr/local/bin/mq-bridge-app
# A missing library fails here, not as a container that restarts until the test times out.
RUN ! ldd /usr/local/bin/mq-bridge-app | grep "not found"
USER 65532
WORKDIR /app
ENTRYPOINT ["/usr/local/bin/mq-bridge-app"]
