#!/bin/bash

# Ensure output directory for the verifier logs exists
mkdir -p /logs/verifier

# Run pytest on test_outputs.py
pytest /tests/test_outputs.py --tb=short

# Check the exit status of pytest ($? = 0 means all tests passed)
if [ $? -eq 0 ]; then
    echo "1.0" > /logs/verifier/reward.txt
    echo "Evaluation passed with score 1.0"
else
    echo "0.0" > /logs/verifier/reward.txt
    echo "Evaluation failed with score 0.0"
fi
