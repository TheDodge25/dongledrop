package app.dongledrop;

import android.net.LocalServerSocket;
import android.net.LocalSocket;

import org.robolectric.annotation.Implementation;
import org.robolectric.annotation.Implements;

import java.io.IOException;

/** Robolectric has no abstract Unix sockets: nobody ever asks for the files here. */
@Implements(LocalServerSocket.class)
public class NoSocket {
    @Implementation
    protected void __constructor__(String name) {
    }

    @Implementation
    protected LocalSocket accept() throws IOException {
        throw new IOException("no sockets here");
    }

    @Implementation
    protected void close() {
    }
}
