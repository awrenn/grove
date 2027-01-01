FROM python:3.14-slim
COPY examples/codex/harness.py e2e/tools_restart.py /opt/grove/
USER 10001:10001
