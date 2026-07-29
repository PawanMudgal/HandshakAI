FROM python:3.12-slim

# Install system dependencies (curl, git, bash, etc.)
RUN apt-get update && apt-get install -y \
    bash \
    curl \
    git \
    && rm -rf /var/lib/apt/lists/*

# Install python test runner dependencies
RUN pip install --no-cache-dir pytest

# Create standard working directories
RUN mkdir -p /app /tests /solution /logs/verifier

# Set working directory
WORKDIR /app

# Copy input data / problem setup into the container (if applicable)
# COPY environment/data/ /app/data/

# Copy tests script and test assertions into the verifier directory
COPY tests/ /tests/

# Make test execution script executable
RUN chmod +x /tests/test.sh