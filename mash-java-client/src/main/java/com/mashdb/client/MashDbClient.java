package com.mashdb.client;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;

import java.io.IOException;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.Map;
import java.util.Objects;

/** Client for the Mash DB HTTP API (GET /health, POST /query). */
public class MashDbClient {

    private final URI queryUri;
    private final URI healthUri;
    private final String bearerToken;
    private final HttpClient http;
    private final ObjectMapper mapper;
    private final Duration timeout;

    public MashDbClient(String baseUrl, String bearerToken) {
        this(baseUrl, bearerToken, Duration.ofSeconds(30));
    }

    public MashDbClient(String baseUrl, String bearerToken, Duration timeout) {
        String base = Objects.requireNonNull(baseUrl, "baseUrl").replaceAll("/+$", "");
        this.bearerToken = Objects.requireNonNull(bearerToken, "bearerToken");
        this.healthUri = URI.create(base + "/health");
        this.queryUri = URI.create(base + "/query");
        this.timeout = Objects.requireNonNull(timeout, "timeout");
        this.http = HttpClient.newBuilder().connectTimeout(timeout).build();
        this.mapper = new ObjectMapper();
    }

    /** Returns true when GET /health responds with 200 (no auth required). */
    public boolean health() {
        HttpRequest request = HttpRequest.newBuilder(healthUri).timeout(timeout).GET().build();
        HttpResponse<String> response = send(request);
        return response.statusCode() == 200;
    }

    /** Runs one SQL statement and returns the output text. SQL errors are returned in the output. */
    public String query(String sql) {
        Objects.requireNonNull(sql, "sql");
        String body;
        try {
            body = mapper.writeValueAsString(Map.of("sql", sql));
        } catch (IOException e) {
            throw new MashDbException("Failed to encode request: " + e.getMessage());
        }

        HttpRequest request = HttpRequest.newBuilder(queryUri)
                .timeout(timeout)
                .header("Authorization", "Bearer " + bearerToken)
                .header("Content-Type", "application/json")
                .POST(HttpRequest.BodyPublishers.ofString(body, StandardCharsets.UTF_8))
                .build();

        HttpResponse<String> response = send(request);
        if (response.statusCode() != 200) {
            throw new MashDbException(response.statusCode(),
                    "Mash DB returned HTTP " + response.statusCode() + ": " + response.body().trim(), null);
        }
        return parseOutput(response.body());
    }

    private String parseOutput(String json) {
        try {
            JsonNode output = mapper.readTree(json).get("output");
            if (output == null || !output.isTextual()) {
                throw new MashDbException("Response is missing the 'output' field: " + json);
            }
            return output.asText();
        } catch (IOException e) {
            throw new MashDbException(200, "Invalid JSON response: " + e.getMessage(), e);
        }
    }

    private HttpResponse<String> send(HttpRequest request) {
        try {
            return http.send(request, HttpResponse.BodyHandlers.ofString(StandardCharsets.UTF_8));
        } catch (IOException e) {
            throw new MashDbException(-1, "Request failed: " + e.getMessage(), e);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new MashDbException(-1, "Request interrupted", e);
        }
    }
}
