ARG DEV_VERSION

FROM ghcr.io/linkerd/dev:${DEV_VERSION}
RUN scurl https://run.linkerd.io/install-edge | sh && \
    mkdir -p "$HOME/bin" && ln -s "$HOME/.linkerd2/bin/linkerd" "$HOME/bin/linkerd"

# Mount points for the Claude and gh config volumes. Docker seeds a new,
# empty named volume with the ownership of its mount point in the image, so
# creating them here (as the code user) keeps them from being root-owned.
RUN mkdir -p "$HOME/.claude" "$HOME/.config/gh"

ENV RUSTFLAGS="--cfg tokio_unstable"

# XXX(ver) This doesn't currently work, because it puts
# /usr/local/cargo/registry into a weird state with regard to permissions.
#RUN rustup toolchain install --profile=minimal nightly
#RUN cargo +nightly install cargo-fuzz
