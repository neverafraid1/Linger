FROM python:3.13-alpine

WORKDIR /app
COPY gateway.py /app/gateway.py

USER 65534:65534
EXPOSE 19803

HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
  CMD python3 -c "import urllib.request; urllib.request.urlopen('http://127.0.0.1:19803/healthz', timeout=2)"

ENTRYPOINT ["python3", "-u", "/app/gateway.py"]
