#!/usr/bin/env bash
set -euo pipefail

BASE_URL="${GW_SMOKE_BASE_URL:-http://127.0.0.1:20129}"

require_json_field() {
  local json="$1"
  local python_expr="$2"
  JSON_BODY="$json" PY_EXPR="$python_expr" python3 - <<'PY'
import ast, json, os, sys

def safe_eval_body_expr(expr: str, body_obj: object) -> object:
    tree = ast.parse(expr, mode="eval")
    def _eval(node: ast.AST) -> object:
        if isinstance(node, ast.Expression):
            return _eval(node.body)
        if isinstance(node, ast.Constant):
            return node.value
        if isinstance(node, ast.Name) and node.id == "body":
            return body_obj
        if isinstance(node, ast.List):
            return [_eval(e) for e in node.elts]
        if isinstance(node, ast.Dict):
            return {_eval(k): _eval(v) for k, v in zip(node.keys, node.values) if k is not None}
        if isinstance(node, ast.BoolOp):
            vals = [_eval(v) for v in node.values]
            return all(vals) if isinstance(node.op, ast.And) else any(vals)
        if isinstance(node, ast.UnaryOp) and isinstance(node.op, ast.Not):
            return not _eval(node.operand)
        if isinstance(node, ast.Compare) and len(node.ops) == 1 and len(node.comparators) == 1:
            left, right = _eval(node.left), _eval(node.comparators[0])
            op = node.ops[0]
            if isinstance(op, ast.Eq):
                return left == right
            if isinstance(op, ast.NotEq):
                return left != right
        if (
            isinstance(node, ast.Call)
            and isinstance(node.func, ast.Attribute)
            and node.func.attr == "get"
            and not node.keywords
            and 1 <= len(node.args) <= 2
        ):
            target = _eval(node.func.value)
            if not isinstance(target, dict):
                return None
            args = [_eval(a) for a in node.args]
            return target.get(*args)
        raise ValueError(f"Disallowed AST node in smoke check: {type(node).__name__}")
    return _eval(tree)

body = json.loads(os.environ["JSON_BODY"])
if not safe_eval_body_expr(os.environ["PY_EXPR"], body):
    print(json.dumps(body, indent=2), file=sys.stderr)
    sys.exit(1)
PY
}

request() {
  local method="$1"
  local path="$2"
  local body="${3:-}"
  local out status payload
  out=$(mktemp)
  if [[ -n "$body" ]]; then
    status=$(curl -sS -o "$out" -w '%{http_code}' \
      -X "$method" \
      -H 'Content-Type: application/json' \
      --data-raw "$body" \
      "$BASE_URL$path")
  else
    status=$(curl -sS -o "$out" -w '%{http_code}' \
      -X "$method" \
      "$BASE_URL$path")
  fi
  payload=$(cat "$out")
  rm -f "$out"
  printf '%s\n%s\n' "$status" "$payload"
}

mapfile -t response < <(request GET '/video/v1/providers')
[[ "${response[0]}" == "200" ]]
require_json_field "${response[1]}" 'body.get("schema_version") == "video.transport.v1" and body.get("providers") == []'

submit_body='{"operation":"text_to_video","model":"unverified-model","prompt":"localhost smoke test","duration_sec":5,"aspect_ratio":"16:9"}'
mapfile -t response < <(request POST '/video/v1/providers/kling_official/tasks' "$submit_body")
[[ "${response[0]}" == "422" ]]
require_json_field "${response[1]}" 'body.get("error", {}).get("code") == "UNSUPPORTED_CAPABILITY"'

mapfile -t response < <(request GET '/video/v1/providers/kling_official/tasks/smoke-task-id')
[[ "${response[0]}" == "404" ]]
require_json_field "${response[1]}" 'body.get("error", {}).get("code") == "NOT_FOUND"'

mapfile -t response < <(request GET '/video/v1/providers/kling_official/tasks/by-key/smoke-idempotency-key')
[[ "${response[0]}" == "501" ]]
require_json_field "${response[1]}" 'body.get("error", {}).get("code") == "RECONCILE_UNSUPPORTED"'

printf 'video facade curl smoke passed against %s\n' "$BASE_URL"
