package com.mashdb.client;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;

/** Runs only when MASH_E2E_URL and MASH_E2E_TOKEN point at a live server. */
class MashDbEndToEndTest {

	private static final String URL = System.getenv("MASH_E2E_URL");
	private static final String TOKEN = System.getenv("MASH_E2E_TOKEN");

	private static MashDbClient client() {
		Assumptions.assumeTrue(URL != null && TOKEN != null, "MASH_E2E_URL/MASH_E2E_TOKEN not set");
		return new MashDbClient(URL, TOKEN);
	}

	@Test
	void healthIsReachable() {
		assertTrue(client().health());
	}

	@Test
	void wrongTokenIsRejectedWith401() {
		Assumptions.assumeTrue(URL != null, "MASH_E2E_URL not set");
		MashDbClient bad = new MashDbClient(URL, "not-the-token");
		MashDbException e = assertThrows(MashDbException.class, () -> bad.query("SELECT 1"));
		assertEquals(401, e.getStatusCode());
	}

	@Test
	void createInsertSelectRoundTrip() {
		MashDbClient db = client();
		String marker = "e2e_" + System.currentTimeMillis();
		db.query("CREATE TABLE e2e_items (id INT, note TEXT)");
		db.query("INSERT INTO e2e_items VALUES (1, '" + marker + "')");
		String out = db.query("SELECT * FROM e2e_items");
		assertTrue(out.contains(marker), "row missing from output: " + out);
	}

	@Test
	void persistedRowIsVisibleAfterRestartCheck() {
		MashDbClient db = client();
		String out = db.query("SELECT * FROM e2e_items");
		assertFalse(out.isBlank());
		if (System.getenv("MASH_E2E_MARKER") != null) {
			assertTrue(out.contains(System.getenv("MASH_E2E_MARKER")), "marker lost after restart");
		}
	}
}
