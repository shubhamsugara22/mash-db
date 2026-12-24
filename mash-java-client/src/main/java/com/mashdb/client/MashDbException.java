package com.mashdb.client;

/** Thrown when the Mash DB API returns a non-200 status or the request fails. */
public class MashDbException extends RuntimeException {

    private final int statusCode;

    public MashDbException(String message) {
        this(-1, message, null);
    }

    public MashDbException(int statusCode, String message, Throwable cause) {
        super(message, cause);
        this.statusCode = statusCode;
    }

    /** HTTP status code, or -1 when no response was received. */
    public int getStatusCode() {
        return statusCode;
    }
}
