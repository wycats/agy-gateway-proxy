use super::*;

fn translate(model: &str, body: Value) -> Result<Value, String> {
    gemini_to_responses_request(model, true, &serde_json::to_vec(&body).unwrap())
}

fn history(contents: Value) -> Result<Value, String> {
    Ok(translate("google/gemini-4-neon-high", json!({"contents":contents}))?["input"].take())
}

fn data(frame: &Bytes) -> Value {
    serde_json::from_slice(frame.strip_prefix(b"data: ").unwrap()).unwrap()
}

fn parts(response: &Value) -> &Value {
    &response["candidates"][0]["content"]["parts"]
}

fn send(stream: &mut ResponsesToGeminiSse, event: Value) -> Vec<Bytes> {
    stream.push(format!("data: {event}\n\n").as_bytes())
}

#[test]
fn routes_only_supported_posts_and_normalizes_once() {
    for model in ["google/gemini", "google%2fgemini", "google%2Fgemini"] {
        let path = format!("/v1beta/models/{model}:streamGenerateContent");
        assert_eq!(
            parse_gemini_route(&Method::POST, &path),
            Ok(Some(Route::Generate {
                model: "google/gemini".into(),
                streaming: true
            }))
        );
        assert_eq!(parse_gemini_route(&Method::GET, &path), Ok(None));
    }
    for (path, model) in [
        (
            "/v1beta1/projects/p/locations/us/publishers/google/models/gemini-high:generateContent",
            "google/gemini-high",
        ),
        (
            "/v1beta/models/google%252Fgemini:generateContent",
            "google%252Fgemini",
        ),
    ] {
        assert_eq!(
            parse_gemini_route(&Method::POST, path),
            Ok(Some(Route::Generate {
                model: model.into(),
                streaming: false
            }))
        );
    }
    for path in [
        "/v1beta/models/:generateContent",
        "/v1beta/models/google//gemini:generateContent",
        "/v1beta/models/id:countTokens",
        "/v1beta1/projects/p/models/id:generateContent",
        "/v1beta:unknown",
    ] {
        assert!(parse_gemini_route(&Method::POST, path).is_err());
    }
    for action in [
        "fetchDefaultConfig",
        "recordCodeAssistMetrics",
        "loadCodeAssist",
    ] {
        assert_eq!(
            parse_gemini_route(&Method::POST, &format!("/v1beta:{action}")),
            Ok(Some(Route::Ack))
        );
    }
    assert_eq!(parse_gemini_route(&Method::POST, "/v1/responses"), Ok(None));
}

#[test]
fn suffix_wins_without_guessing_a_positive_budget() {
    for (model, thinking, effort) in [
        (
            "anthropic/claude-opus-5.5-max",
            json!({"thinkingLevel":"LOW","thinkingBudget":0}),
            "max",
        ),
        (
            "google/neon-xhigh",
            json!({"thinkingBudget":32768}),
            "xhigh",
        ),
        ("google/neon", json!({"thinkingLevel":"MINIMAL"}), "minimal"),
        ("google/neon", json!({"thinkingBudget":0}), "none"),
        ("google/neon", json!({"thinkingBudget":16384}), ""),
        ("google/neon", json!({}), ""),
    ] {
        let request = translate(model,json!({"contents":[],"generationConfig":{"thinkingConfig":thinking,"topP":0.7,"temperature":0.2}})).unwrap();
        if effort.is_empty() {
            assert!(request.get("reasoning").is_none());
        } else {
            assert_eq!(
                request["reasoning"],
                json!({"effort":effort,"summary":"auto"})
            );
        }
        assert_eq!(request["temperature"], 0.2);
        assert_eq!(request["top_p"], 0.7);
    }
}

#[test]
fn interrupted_calls_are_pruned_and_explicit_ids_reserved_before_fifo() {
    let input = history(json!([
        {"role":"model","parts":[{"thought":true,"text":"interrupted"},{"functionCall":{"name":"read"}}]},
        {"role":"user","parts":[{"text":"instead"}]},
        {"role":"model","parts":[{"text":"ok"},{"functionCall":{"name":"read","id":"call_agy_0"}}, {"functionCall":{"name":"read"}}, {"functionCall":{"name":"other"}}]},
        {"role":"function","parts":[{"functionResponse":{"name":"read","response":{"output":"second"}}}, {"text":"compare"}, {"functionResponse":{"name":"read","id":"call_agy_0","response":{"output":"first","ok":true}}}, {"inlineData":{"mimeType":"video/mp4; codecs=h264","data":"AA+/"}}]}
    ])).unwrap();
    assert_eq!(input.as_array().unwrap().len(), 7);
    assert_eq!(input[0]["content"][0]["text"], "instead");
    assert_eq!(input[1]["content"][0]["text"], "ok");
    assert_eq!(input[2]["call_id"], "call_agy_0");
    assert_eq!(input[3]["call_id"], "call_agy_2");
    assert_eq!(input[4]["call_id"], input[3]["call_id"]);
    assert_eq!(
        input[4]["output"],
        json!([{"type":"input_text","text":"second"}])
    );
    assert_eq!(input[5]["call_id"], input[2]["call_id"]);
    assert_eq!(
        serde_json::from_str::<Value>(input[5]["output"][0]["text"].as_str().unwrap()).unwrap(),
        json!({"output":"first","ok":true})
    );
    assert_eq!(
        input[6]["content"],
        json!([{"type":"input_text","text":"compare"},{"type":"input_file","file_data":"data:video/mp4;base64,AA+/","filename":"attachment.mp4"}])
    );
}

#[test]
fn rejects_ambiguous_or_orphaned_results() {
    for (calls, results, diagnostic) in [
        (
            json!([{"functionCall":{"name":"x"}},{"functionCall":{"name":"x"}}]),
            json!([{"functionResponse":{"name":"x"}}]),
            "Ambiguous",
        ),
        (
            json!([]),
            json!([{"functionResponse":{"name":"x"}}]),
            "Orphan",
        ),
        (
            json!([{"functionCall":{"name":"x","id":"a"}}]),
            json!([{"functionResponse":{"name":"y","id":"a"}}]),
            "mismatched",
        ),
        (
            json!([{"functionCall":{"name":"x","id":"a"}},{"functionCall":{"name":"x","id":"a"}}]),
            json!([]),
            "Duplicate",
        ),
        (
            json!([{"functionCall":{"name":"x","id":"a"}}]),
            json!([{"functionResponse":{"name":"x","id":"a"}},{"functionResponse":{"name":"x","id":"a"}}]),
            "duplicate",
        ),
    ] {
        let error =
            history(json!([{"role":"model","parts":calls},{"role":"user","parts":results}]))
                .unwrap_err();
        assert!(error.contains(diagnostic), "{error}");
    }
}

#[test]
fn validates_referenced_media_in_messages_and_tool_results() {
    let pdf =
        json!({"fileData":{"fileUri":"https://example.org/document","mimeType":"application/pdf"}});
    let image = json!({"fileData":{"fileUri":"http://example.org/photo","mimeType":"image/jpeg"}});
    let input = history(json!([
        {"parts":[pdf,image]}, {"role":"model","parts":[{"functionCall":{"name":"x"}}]},
        {"parts":[{"functionResponse":{"name":"x","response":{},"parts":[image,pdf]}}]}
    ]))
    .unwrap();
    assert_eq!(
        input[0]["content"][0],
        json!({"type":"input_file","file_url":"https://example.org/document","filename":"attachment.pdf"})
    );
    assert_eq!(
        input[0]["content"][1],
        json!({"type":"input_image","image_url":"http://example.org/photo"})
    );
    assert_eq!(input[2]["output"][1], input[0]["content"][1]);
    assert_eq!(input[2]["output"][2], input[0]["content"][0]);
    for uri in ["gs://a/b", "file:///tmp/x", "https://"] {
        assert!(
            history(json!([{"parts":[{"fileData":{"fileUri":uri}}]}]))
                .unwrap_err()
                .contains("fileUri")
        );
    }
}

#[test]
fn schemas_are_normalized_only_at_proto_schema_positions() {
    let literal = json!({"type":"STRING","minItems":"4"});
    let schema = json!({"type":"OBJECT","propertyOrdering":["Description"],"minProperties":"1","maxProperties":"5",
        "properties":{"title":{"type":"ARRAY","minItems":"1","maxItems":"4","items":{"type":"INTEGER","enum":["2","3"],"nullable":true}},
            "Description":{"type":"STRING","format":"enum","minLength":"1","maxLength":"4","default":literal,"example":literal,"enum":["OBJECT",literal]},
            "type":{"anyOf":[{"oneOf":[{"allOf":[{"type":"BOOLEAN","enum":["false"]}]}]}]}},
        "additionalProperties":{"type":"NUMBER","enum":["1.5"]}});
    let req = translate("test", json!({"contents":[],"tools":[{"functionDeclarations":[{"name":"f","parameters":schema},{"name":"g"}]}],"generationConfig":{"responseMimeType":"application/json","responseSchema":schema}})).unwrap();
    let normalized = &req["tools"][0]["parameters"];
    assert_eq!(
        normalized["properties"]["title"],
        json!({"type":"array","minItems":1,"maxItems":4,"items":{"type":["integer","null"],"enum":[2,3,null]}})
    );
    assert_eq!(
        normalized["properties"]["Description"],
        json!({"type":"string","minLength":1,"maxLength":4,"default":literal,"example":literal,"enum":["OBJECT",literal]})
    );
    assert_eq!(
        normalized["properties"]["type"]["anyOf"][0]["oneOf"][0]["allOf"][0],
        json!({"type":"boolean","enum":[false]})
    );
    assert_eq!(normalized["additionalProperties"]["enum"], json!([1.5]));
    assert_eq!(normalized["minProperties"], 1);
    assert_eq!(normalized["maxProperties"], 5);
    assert!(normalized.get("propertyOrdering").is_none());
    assert_eq!(
        req["tools"][1]["parameters"],
        json!({"type":"object","properties":{}})
    );
    assert_eq!(req["tools"][1]["strict"], false);
    assert_eq!(req["text"]["format"]["schema"], *normalized);
    let req = translate("test",json!({"contents":[],"generationConfig":{"responseMimeType":"application/json","responseJsonSchema":literal}})).unwrap();
    assert_eq!(req["text"]["format"]["schema"], literal);
}

#[test]
fn tool_choices_keep_allowlists() {
    let f = json!({"type":"function","name":"f"});
    let g = json!({"type":"function","name":"g"});
    for (mode, allowed, choice) in [
        ("AUTO", json!([]), json!("auto")),
        ("NONE", json!(["f"]), json!("none")),
        ("ANY", json!([]), json!("required")),
        ("ANY", json!(["f"]), f.clone()),
        (
            "ANY",
            json!(["f", "g"]),
            json!({"type":"allowed_tools","mode":"required","tools":[f,g]}),
        ),
        (
            "AUTO",
            json!(["f"]),
            json!({"type":"allowed_tools","mode":"auto","tools":[f]}),
        ),
    ] {
        let req = translate("m",json!({"contents":[],"tools":[{"googleSearchRetrieval":{}}],"toolConfig":{"functionCallingConfig":{"mode":mode,"allowedFunctionNames":allowed}}})).unwrap();
        assert_eq!(req["tool_choice"], choice);
        assert_eq!(req["tools"], json!([{"type":"web_search"}]));
    }
}

#[test]
fn claude_multiblock_and_redacted_replay_survives_coalescing_and_model_switch() {
    let result = responses_to_gemini_unary(&json!({"output":[
        {"type":"reasoning","content":[{"text":"First 🌱  "}],"summary":[{"text":"truncated"}],"encrypted_content":"sig_first"},
        {"type":"reasoning","encrypted_content":"sig_redacted"},
        {"type":"reasoning","content":[{"text":"\nsecond"}],"encrypted_content":"sig_last"},
        {"type":"function_call","name":"read","arguments":""}
    ]})).unwrap();
    let p = parts(&result);
    assert_eq!(p[0]["text"], "First 🌱  ");
    let blob = STANDARD
        .decode(p[2]["thoughtSignature"].as_str().unwrap())
        .unwrap();
    assert!(blob.starts_with(b"agyv1:"));
    let input = history(
        json!([{"role":"model","parts":[{"thought":true,"text":"First 🌱 second"},p[2]]},
        {"role":"user","parts":[{"functionResponse":{"name":"read","response":{"output":"ok"}}}]}]),
    )
    .unwrap();
    for (i, text, sig) in [
        (0, "First 🌱  ", "sig_first"),
        (1, "", "sig_redacted"),
        (2, "\nsecond", "sig_last"),
    ] {
        assert_eq!(
            input[i],
            json!({"type":"reasoning","content":[{"type":"reasoning_text","text":text}],"encrypted_content":sig})
        );
    }
    assert!(input[3].get("encrypted_content").is_none());
}

#[test]
fn text_only_signature_and_foreign_signature_policy() {
    for encrypted in ["opaque_token_1", "gAAAAopaque", "opaque_token_2"] {
        let result = responses_to_gemini_unary(&json!({"output":[{"type":"reasoning","summary":[{"text":"think"}],"encrypted_content":encrypted},{"type":"message","content":[{"type":"output_text","text":"answer"}]}]})).unwrap();
        assert_eq!(parts(&result)[2]["text"], "");
        let input = history(json!([result["candidates"][0]["content"]])).unwrap();
        assert_eq!(input[0]["encrypted_content"], encrypted);
        assert_eq!(input[1]["content"][0]["text"], "answer");
    }
    for raw in [
        STANDARD.encode("opaque_raw"),
        STANDARD.encode("agyv1:broken"),
        "invalid".to_string(),
    ] {
        let input = history(json!([{"role":"model","parts":[{"thought":true,"text":"think","thoughtSignature":raw}]}])).unwrap();
        assert!(input[0].get("encrypted_content").is_none());
    }
}

#[test]
fn terminal_commits_ordered_calls_once_with_final_per_call_signatures() {
    let mut stream = ResponsesToGeminiSse::default();
    for event in [
        json!({"type":"response.output_text.delta","delta":"\n","output_index":0}),
        json!({"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","name":"b","arguments":""}}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","name":"a","arguments":""}}),
        json!({"type":"response.output_text.delta","output_index":4,"delta":"after"}),
    ] {
        assert!(send(&mut stream, event).is_empty());
    }
    let terminal = json!({"type":"response.completed","response":{"output":[
        {"output_index":2,"type":"function_call","name":"b","arguments":"{\"x\":1}","encrypted_content":"sig_b"},
        {"output_index":1,"type":"function_call","name":"a","arguments":"","encrypted_content":"sig_a"},
        {"output_index":3,"type":"function_call","name":"c","arguments":"{}"},
        {"output_index":4,"type":"message","content":[{"type":"output_text","text":"after"}]},
        {"output_index":5,"type":"reasoning","encrypted_content":"sig_a"}],
        "provider_metadata":{"vertex":{"groundingMetadata":{"webSearchQueries":["q"]}}}}});
    let frames = send(&mut stream, terminal.clone());
    assert_eq!(frames.len(), 1);
    assert!(send(&mut stream, terminal).is_empty());
    assert!(stream.fail("EOF").is_none());
    let result = data(&frames[0]);
    assert_eq!(
        result["candidates"][0]["groundingMetadata"]["webSearchQueries"][0],
        "q"
    );
    let mut p = parts(&result).clone();
    assert_eq!(p[0]["text"], "\n");
    assert_eq!(p[1]["functionCall"], json!({"name":"a","args":{}}));
    assert_eq!(p[2]["functionCall"], json!({"name":"b","args":{"x":1}}));
    assert!(
        p[2].as_object_mut()
            .unwrap()
            .remove("thoughtSignature")
            .is_some()
    );
    assert_eq!(p[4]["text"], "after");
    let req = translate("anthropic/claude-opus-5.5-high",json!({"contents":[{"role":"model","parts":p},{"role":"user","parts":[{"functionResponse":{"name":"a"}},{"functionResponse":{"name":"b"}},{"functionResponse":{"name":"c"}}]}]})).unwrap();
    assert_eq!(req["input"][1]["encrypted_content"], "sig_a");
    assert_eq!(req["input"][2]["encrypted_content"], "sig_b");
    assert!(req["input"][3].get("encrypted_content").is_none());
}

#[test]
fn incomplete_call_batch_preserves_a_surviving_second_signature_on_its_own_call() {
    let mut stream = ResponsesToGeminiSse::default();
    let frames = send(
        &mut stream,
        json!({
            "type":"response.incomplete", "response":{
                "incomplete_details":{"reason":"max_output_tokens"},
                "output":[
                    {"type":"function_call","arguments":"","name":"a","encrypted_content":"first"},
                    {"type":"function_call","arguments":"","name":"b","encrypted_content":"second"}
                ]
            }
        }),
    );
    let mut p = parts(&data(&frames[0])).clone();
    p[0].as_object_mut().unwrap().remove("thoughtSignature");
    let input = history(json!([
        {"role":"model","parts":p},
        {"role":"function","parts":[{"functionResponse":{"name":"a"}},{"functionResponse":{"name":"b"}}]}
    ])).unwrap();
    assert!(input[0].get("encrypted_content").is_none());
    assert_eq!(input[1]["encrypted_content"], "second");
}

#[test]
fn streaming_deltas_and_whitespace_are_partition_independent() {
    let wire = ": heartbeat\n\nevent: response.reasoning.delta\r\ndata: {\"type\":\"response.reasoning.delta\",\r\ndata: \"delta\":\"🌱\"}\r\n\r\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"two\"}\n\ndata: {\"type\":\"response.reasoning.delta\",\"delta\":\"\"}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"\\n\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\ndata: [DONE]\n\n".as_bytes();
    for split in 0..=wire.len() {
        let mut stream = ResponsesToGeminiSse::default();
        let mut frames = stream.push(&wire[..split]);
        frames.extend(stream.push(&wire[split..]));
        assert_eq!(frames.len(), 3);
        assert_eq!(
            parts(&data(&frames[0]))[0],
            json!({"thought":true,"text":"🌱"})
        );
        assert_eq!(parts(&data(&frames[1]))[0]["text"], "two");
        assert_eq!(*parts(&data(&frames[2])), json!([]));
        assert_eq!(data(&frames[2])["candidates"][0]["finishReason"], "STOP");
    }
}

#[test]
fn whitespace_flushes_before_text_and_refusal_and_incomplete_is_not_stop() {
    for (reason, finish) in [
        ("max_output_tokens", "MAX_TOKENS"),
        ("content_filter", "SAFETY"),
        ("pause_turn", "OTHER"),
    ] {
        let mut stream = ResponsesToGeminiSse::default();
        assert!(
            send(
                &mut stream,
                json!({"type":"response.output_text.delta","delta":" "})
            )
            .is_empty()
        );
        let event = if finish == "SAFETY" {
            "response.refusal.delta"
        } else {
            "response.output_text.delta"
        };
        let frames = send(&mut stream, json!({"type":event,"delta":"answer"}));
        assert_eq!(parts(&data(&frames[0]))[0]["text"], " answer");
        let resp = json!({"status":"incomplete","incomplete_details":{"reason":reason},"output":[],"usage":{"input_tokens":5,"output_tokens":2,"output_tokens_details":{"reasoning_tokens":3},"input_tokens_details":{"cached_tokens":4}}});
        let unary = responses_to_gemini_unary(&resp).unwrap();
        let frames = send(
            &mut stream,
            json!({"type":"response.incomplete","response":resp}),
        );
        assert_eq!(unary, data(&frames[0]));
        assert_eq!(unary["candidates"][0]["finishReason"], finish);
        assert_eq!(
            unary["usageMetadata"],
            json!({"promptTokenCount":5,"candidatesTokenCount":0,"cachedContentTokenCount":4,"thoughtsTokenCount":3,"totalTokenCount":7})
        );
        assert!(stream.fail("late error").is_none());
    }
}

#[test]
fn errors_are_raw_and_absorbing_even_after_partial_output() {
    for (error, expected) in [
        (json!({"code":"gateway_stream_timeout"}), 504),
        (json!({"code":"gateway_stream_terminated"}), 502),
        (json!({"type":"rate_limit_error"}), 429),
        (json!({"type":"authentication_error"}), 401),
        (json!({"type":"permission_error"}), 403),
        (json!({"type":"invalid_request_error"}), 400),
        (
            json!({"type":"not_found_error","code":"model_not_found"}),
            404,
        ),
        (json!({"type":"server_error","code":"503"}), 503),
        (json!({"code":418}), 418),
        (json!({"code":200}), 502),
    ] {
        for event in [
            json!({"type":"response.failed","response":{"error":error}}),
            json!({"type":"error","error":error}),
        ] {
            let mut stream = ResponsesToGeminiSse::default();
            assert_eq!(
                send(
                    &mut stream,
                    json!({"type":"response.output_text.delta","delta":"partial"})
                )
                .len(),
                1
            );
            let frames = send(&mut stream, event);
            assert_eq!(frames.len(), 1);
            assert_eq!(
                serde_json::from_slice::<Value>(&frames[0]).unwrap()["error"]["code"],
                expected
            );
            assert!(
                send(
                    &mut stream,
                    json!({"type":"response.completed","response":{"output":[]}})
                )
                .is_empty()
            );
            assert!(stream.fail("EOF").is_none());
        }
    }
}

#[test]
fn flat_error_event_and_conflicting_terminal_labels_cannot_become_success() {
    for (wire, code) in [
        (
            "event: error\ndata: {\"type\":\"rate_limit_error\",\"message\":\"busy\"}\n\n",
            429,
        ),
        (
            "data: {\"type\":\"error\",\"code\":503,\"message\":\"unavailable\"}\n\n",
            503,
        ),
        (
            "event: response.failed\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
            502,
        ),
    ] {
        let mut stream = ResponsesToGeminiSse::default();
        let frames = stream.push(wire.as_bytes());
        assert_eq!(frames.len(), 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&frames[0]).unwrap()["error"]["code"],
            code
        );
        assert!(stream.done());
    }
}

#[test]
fn malformed_frames_and_calls_cannot_commit_an_earlier_call() {
    let invalid = json!({"type":"response.completed","response":{"output":[{"type":"function_call","name":"ok","arguments":"{}"},{"type":"function_call","name":"bad","arguments":"{"}]}});
    for raw in ["not-json".into(),"[DONE]".into(),"{}".into(),invalid.to_string(),json!({"type":"response.incomplete","response":{"output":[],"incomplete_details":{"reason":"unknown"}}}).to_string()] {
        let mut stream = ResponsesToGeminiSse::default();
        let frames = stream.push(format!("data: {raw}\n\n").as_bytes());
        assert_eq!(frames.len(),1);
        assert_eq!(serde_json::from_slice::<Value>(&frames[0]).unwrap()["error"]["code"],502);
        assert!(stream.done());
    }
}


#[test]
fn redacted_thinking_and_interleaved_reasoning_preserve_exact_position_on_replay() {
    // Variant 1: Claude turn with redacted (empty-text) thinking -> preamble text -> tool call.
    let redacted_turn = responses_to_gemini_unary(&json!({"output":[
        {"type":"reasoning","encrypted_content":"sig_redacted_lead"},
        {"type":"message","content":[{"type":"output_text","text":"Let me check that."}]},
        {"type":"function_call","name":"read_file","arguments":"{\"Path\":\"a.png\"}"}
    ]}))
    .unwrap();
    let p = parts(&redacted_turn);
    // No empty thought part emitted ahead of text; signature rides on functionCall.
    assert_eq!(p[0]["text"], "Let me check that.");
    assert!(p[1]["thoughtSignature"].is_string());
    let replayed = history(json!([
        {"role":"model","parts":p},
        {"role":"user","parts":[{"functionResponse":{"name":"read_file","response":{"output":"ok"}}}]}
    ]))
    .unwrap();
    assert_eq!(replayed[0]["type"], "reasoning");
    assert_eq!(replayed[0]["encrypted_content"], "sig_redacted_lead");
    assert_eq!(replayed[1]["type"], "message");
    assert_eq!(replayed[1]["content"][0]["text"], "Let me check that.");
    assert_eq!(replayed[2]["type"], "function_call");

    // Variant 2: Text-only turn with empty-text thinking -> trailing empty thought sig replays BEFORE text.
    let text_only = responses_to_gemini_unary(&json!({"output":[
        {"type":"reasoning","encrypted_content":"sig_text_only_redacted"},
        {"type":"message","content":[{"type":"output_text","text":"Final answer."}]}
    ]}))
    .unwrap();
    let replayed_text = history(json!([text_only["candidates"][0]["content"]])).unwrap();
    assert_eq!(replayed_text[0]["type"], "reasoning");
    assert_eq!(replayed_text[0]["encrypted_content"], "sig_text_only_redacted");
    assert_eq!(replayed_text[1]["type"], "message");
    assert_eq!(replayed_text[1]["content"][0]["text"], "Final answer.");

    // Variant 3: Interleaved [reasoning A, text, reasoning B, call] preserves exact interleaving.
    let interleaved = responses_to_gemini_unary(&json!({"output":[
        {"type":"reasoning","content":[{"text":"step A"}],"encrypted_content":"sig_step_a"},
        {"type":"message","content":[{"type":"output_text","text":"midway text"}]},
        {"type":"reasoning","content":[{"text":"step B"}],"encrypted_content":"sig_step_b"},
        {"type":"function_call","name":"read_file","arguments":"{}"}
    ]}))
    .unwrap();
    // Simulate Antigravity coalescing/dropping thought text parts and preserving only text + call+sig.
    let p_int = parts(&interleaved);
    let call_part = p_int
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x.get("functionCall").is_some())
        .unwrap();
    let replayed_int = history(json!([
        {"role":"model","parts":[{"text":"midway text"}, call_part]},
        {"role":"user","parts":[{"functionResponse":{"name":"read_file","response":{"output":"ok"}}}]}
    ]))
    .unwrap();
    assert_eq!(replayed_int[0]["type"], "reasoning");
    assert_eq!(replayed_int[0]["encrypted_content"], "sig_step_a");
    assert_eq!(replayed_int[1]["type"], "message");
    assert_eq!(replayed_int[1]["content"][0]["text"], "midway text");
    assert_eq!(replayed_int[2]["type"], "reasoning");
    assert_eq!(replayed_int[2]["encrypted_content"], "sig_step_b");
    assert_eq!(replayed_int[3]["type"], "function_call");
}

#[test]
fn streamed_text_dedupe_keys_on_item_id_when_terminal_output_index_shifts() {
    let mut stream = ResponsesToGeminiSse::default();
    // Stream delta arrived at output_index 1 (e.g. output_index 0 was an uncompleted item),
    // but terminal output[] omits item 0 so msg_1 sits at array index 0.
    let f1 = send(
        &mut stream,
        json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":1,"delta":"hello"}),
    );
    assert_eq!(f1.len(), 1);
    assert_eq!(parts(&data(&f1[0]))[0]["text"], "hello");

    let f2 = send(
        &mut stream,
        json!({"type":"response.completed","response":{"status":"completed","output":[
            {"type":"message","id":"msg_1","content":[{"type":"output_text","text":"hello"}]},
            {"type":"message","id":"msg_2","content":[{"type":"output_text","text":"unstreamed"}]}
        ]}}),
    );
    assert_eq!(f2.len(), 1);
    let final_chunk = data(&f2[0]);
    let final_parts = parts(&final_chunk).as_array().unwrap();
    // msg_1 must NOT be duplicated, and msg_2 (different id) must NOT be dropped.
    assert_eq!(final_parts.len(), 1);
    assert_eq!(final_parts[0]["text"], "unstreamed");
}

#[test]
fn schema_nulls_array_types_empty_text_and_null_generation_config_are_clean() {
    let req = translate(
        "google/gemini-4-neon-high",
        json!({
            "contents": [
                {"role":"user","parts":[{"text":""},{"text":"hello"}]},
                {"role":"model","parts":[{"functionCall":{"name":"t"}}]},
                {"role":"user","parts":[{"functionResponse":{"name":"t"}}]}
            ],
            "tools": [{"functionDeclarations": [
                {
                    "name": "t",
                    "parametersJsonSchema": null,
                    "parameters": {
                        "type": ["OBJECT", "NULL"],
                        "properties": {
                            "x": {"type": ["STRING"], "nullable": true}
                        },
                        "$defs": {"Item": {"type": "INTEGER"}},
                        "prefixItems": [{"type": "BOOLEAN"}]
                    }
                }
            ]}],
            "generationConfig": {"temperature": null, "topP": null, "maxOutputTokens": null}
        }),
    )
    .unwrap();
    assert_eq!(
        req["input"][0]["content"],
        json!([{"type":"input_text","text":"hello"}])
    );
    assert_eq!(
        req["input"][2]["output"],
        json!([{"type":"input_text","text":"{}"}])
    );
    let params = &req["tools"][0]["parameters"];
    assert_eq!(params["type"], json!(["object", "null"]));
    assert_eq!(params["properties"]["x"]["type"], json!(["string", "null"]));
    assert_eq!(params["$defs"]["Item"]["type"], "integer");
    assert_eq!(params["prefixItems"][0]["type"], "boolean");
    assert!(req.get("temperature").is_none());
    assert!(req.get("top_p").is_none());
    assert!(req.get("max_output_tokens").is_none());
}
