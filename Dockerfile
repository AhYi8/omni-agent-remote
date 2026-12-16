FROM python:3.12-slim
RUN pip install --no-cache-dir pillow \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY gateway.py admin.html agent.ps1 install.ps1 uninstall.ps1 /app/
COPY vendor /app/vendor
RUN chmod 644 /app/gateway.py /app/admin.html /app/agent.ps1 /app/install.ps1 /app/uninstall.ps1 /app/vendor/*
RUN useradd -r -u 10001 mcpgw && mkdir -p /state \
    && chown -R mcpgw:mcpgw /state
USER mcpgw
ENV DATA_DIR=/state LISTEN_HOST=0.0.0.0 LISTEN_PORT=8766
# Optional: mount a volume at /state to persist tokens/hosts/settings.
# Without a mount the instance is ephemeral but fully functional.
VOLUME ["/state"]
EXPOSE 8766
HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
  CMD python3 -c "import urllib.request;urllib.request.urlopen('http://127.0.0.1:8766/healthz',timeout=3)"
CMD ["python3", "/app/gateway.py", "serve"]
