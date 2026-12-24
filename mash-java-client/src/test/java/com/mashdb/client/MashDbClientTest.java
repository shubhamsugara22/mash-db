package com.mashdb.client;

import com.sun.net.httpserver.HttpServer;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import java.io.IOException;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

class MashDbClientTest {

	private static final String TOKEN = "test-token";

	private HttpServer server;
	private MashDbClient client;
	private final AtomicReference<String> lastAuth = new AtomicReference<>();
	private final AtomicReference<String> lastBody = new AtomicReference<>();
	private volatile int queryStatus = 200;
	private volatile String queryResponse = "{\"output\": \"Executed.\"}";

	@BeforeEach
	void start() throws IOException {
		server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
		server.createContext("/health", exchange -> reply(exchange, 200, "ok"));
		server.createContext("/query", exchange -> {
			lastAuth.set(exchange.getRequestHeaders().getFirst("Authorization"));
			lastBody.set(new String(exchange.getRequestBody().readAllBytes(), StandardCharsets.UTF_8));
			reply(exchange, queryStatus, queryResponse);
		});
		server.start();
		String base = "http://127.0.0.1:" + server.getAddress().getPort();
		client = new MashDbClient(base + "/", TOKEN);
	}

	@AfterEach
	void stop() {
		server.stop(0);
	}

	@Test
	void healthReturnsTrueOnOk() {
		assertTrue(client.health());
	}

	@Test
	void queryReturnsOutputAndSendsBearerToken() {
		assertEquals("Executed.", client.query("SELECT * FROM users"));
		assertEquals("Bearer " + TOKEN, lastAuth.get());
		assertTrue(lastBody.get().contains("\"sql\""));
		assertTrue(lastBody.get().contains("SELECT * FROM users"));
	}

	@Test
	void sqlErrorsAreReturnedInOutput() {
		queryResponse = "{\"output\": \"Error: Table 'x' does not exist\"}";
		assertEquals("Error: Table 'x' does not exist", client.query("SELECT * FROM x"));
	}

	@Test
	void unauthorizedThrowsWithStatus() {
		queryStatus = 401;
		queryResponse = "invalid or missing bearer token";
		MashDbException e = assertThrows(MashDbException.class, () -> client.query("SELECT 1"));
		assertEquals(401, e.getStatusCode());
	}

	@Test
	void badRequestThrowsWithStatus() {
		queryStatus = 400;
		queryResponse = "body must be JSON like {\"sql\": \"...\"}";
		MashDbException e = assertThrows(MashDbException.class, () -> client.query("SELECT 1"));
		assertEquals(400, e.getStatusCode());
	}

	@Test
	void missingOutputFieldThrows() {
		queryResponse = "{\"result\": \"x\"}";
		assertThrows(MashDbException.class, () -> client.query("SELECT 1"));
	}

	@Test
	void unreachableServerThrowsWithoutStatus() {
		MashDbClient down = new MashDbClient("http://127.0.0.1:1", TOKEN);
		MashDbException e = assertThrows(MashDbException.class, () -> down.query("SELECT 1"));
		assertEquals(-1, e.getStatusCode());
	}

	private static void reply(com.sun.net.httpserver.HttpExchange exchange, int status, String body)
			throws IOException {
		byte[] bytes = body.getBytes(StandardCharsets.UTF_8);
		exchange.getResponseHeaders().add("Content-Type", "application/json");
		exchange.sendResponseHeaders(status, bytes.length);
		try (OutputStream out = exchange.getResponseBody()) {
			out.write(bytes);
		}
	}
}
