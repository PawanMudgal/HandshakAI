import json
from pathlib import Path


def test_output_file_exists():
    output_path = Path("/app/output.json")
    assert output_path.exists(), "Expected /app/output.json to exist"


def test_output_contains_expected_keys():
    output_path = Path("/app/output.json")
    data = json.loads(output_path.read_text())

    assert isinstance(data, dict), "Output should be a JSON object"
    assert "status" in data, "Output JSON must contain 'status'"
    assert "result" in data, "Output JSON must contain 'result'"


def test_status_is_success():
    data = json.loads(Path("/app/output.json").read_text())
    assert data["status"] == "success", "Expected status to be 'success'"


def test_result_is_number():
    data = json.loads(Path("/app/output.json").read_text())
    assert isinstance(data["result"], (int, float)), "Expected result to be a number"
