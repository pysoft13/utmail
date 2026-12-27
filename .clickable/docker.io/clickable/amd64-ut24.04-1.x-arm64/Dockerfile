FROM docker.io/clickable/amd64-ut24.04-1.x-arm64
LABEL base_image_hash="sha256:b0693d103d3da99e86d91e8cd3403d60265a9253c479e3caa4ebf4ca071c345b"
ARG GOPATH="/home/thierry/.clickable/go"
ARG SDK_FRAMEWORK="ubuntu-touch-24.04-1.x"
ARG CLICK_FRAMEWORK="ubuntu-touch-24.04-1.x"
ARG CLICK_FRAMEWORK_BASE="24.04-1.x"
ARG APPARMOR_POLICY="2404.1"
ARG QT_VERSION="5.12"
ARG ARCH="arm64"
ARG ARCH_TRIPLET="aarch64-linux-gnu"
ARG ARCH_RUST="aarch64-unknown-linux-gnu"
ARG NUM_PROCS="8"
ARG ROOT="/home/thierry/projets/ubuntu_touch/proton_rust"
ARG BUILD_DIR="/home/thierry/projets/ubuntu_touch/proton_rust/build/aarch64-linux-gnu/app"
ARG SRC_DIR="/home/thierry/projets/ubuntu_touch/proton_rust"
ARG INSTALL_DIR="/home/thierry/projets/ubuntu_touch/proton_rust/build/aarch64-linux-gnu/app/install"
ARG CLICK_LD_LIBRARY_PATH="/home/thierry/projets/ubuntu_touch/proton_rust/build/aarch64-linux-gnu/app/install/lib/aarch64-linux-gnu"
ARG CLICK_PATH="/home/thierry/projets/ubuntu_touch/proton_rust/build/aarch64-linux-gnu/app/install/lib/aarch64-linux-gnu/bin"
ARG CLICK_QML2_IMPORT_PATH="/home/thierry/projets/ubuntu_touch/proton_rust/build/aarch64-linux-gnu/app/install/lib/aarch64-linux-gnu"

RUN rustup default 1.100.1
RUN rustup target add aarch64-unknown-linux-gnu