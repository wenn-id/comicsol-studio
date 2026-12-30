# syntax=docker/dockerfile:1
# Comic Sol Studio container image (native Rust+Blood engine).
#
# Supply the pinned native `comic-sol` binary (matching ENGINE_COMMIT) on the
# build context at `engine/comic-sol` before building (see
# docs/container-deployment.md).

ARG PYTHON_IMAGE=python:3.11-slim

FROM ${PYTHON_IMAGE} AS builder
WORKDIR /build
COPY pyproject.toml README.md LICENSE ENGINE_COMMIT ./
COPY comicsol_studio ./comicsol_studio
RUN pip install --no-cache-dir "build==1.2.2.post1" "setuptools==84.0.0" \
    && python -m build --no-isolation --wheel .

FROM ${PYTHON_IMAGE} AS runtime
ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    COMIC_SOL_BIN=/usr/local/bin/comic-sol \
    COMICSOL_STUDIO_DATA_ROOT=/var/lib/comicsol-studio \
    COMICSOL_STUDIO_HOST=0.0.0.0 \
    COMICSOL_STUDIO_ALLOW_BRIDGE_BIND=1 \
    COMICSOL_STUDIO_PORT=8766

RUN useradd --system --uid 10001 --create-home comicsol \
    && mkdir -p /var/lib/comicsol-studio \
    && chown comicsol:comicsol /var/lib/comicsol-studio

COPY --from=builder /build/dist/ /tmp/wheels/
COPY engine/comic-sol /usr/local/bin/comic-sol
RUN chmod 0555 /usr/local/bin/comic-sol \
    && /usr/local/bin/comic-sol --version \
    && pip install --no-cache-dir /tmp/wheels/*.whl \
    && rm -rf /tmp/wheels \
    && python -c "import importlib.util as u, sys; sys.exit(u.find_spec('comic_sol_product') is not None or u.find_spec('comic_sol_web') is not None)"

USER comicsol
VOLUME ["/var/lib/comicsol-studio"]
EXPOSE 8766
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD python -c "import os,urllib.request,sys;port=os.environ.get('COMICSOL_STUDIO_PORT','8766');sys.exit(0 if urllib.request.urlopen(f'http://127.0.0.1:{port}/healthz',timeout=4).status==200 else 1)"

CMD ["python", "-m", "comicsol_studio"]
