#!/bin/bash
set -e  # Exit immediately if a command exits with a non-zero status

# Step 1: Navigate to the working workspace directory inside the container
cd /app

python3 -c "
import json

data = {'status': 'success', 'result': 42}

with open('/app/output.json', 'w') as f:
    json.dump(data, f)
"
