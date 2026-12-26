package app.dongledrop;

import android.hardware.usb.UsbDevice;

import java.lang.reflect.Array;
import java.lang.reflect.Constructor;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;

/** A USB adapter to plug into Robolectric's UsbManager. Android's own builder for one is hidden. */
final class Adapter {
    private Adapter() {
    }

    static UsbDevice make() throws Exception {
        return make(0x2357, 0x012e, "/dev/bus/usb/001/002");
    }

    static UsbDevice make(int vendor, int product, String name) throws Exception {
        Class<?> builder = Class.forName("android.hardware.usb.UsbDevice$Builder");
        Constructor<?> k = builder.getDeclaredConstructors()[0];
        k.setAccessible(true);
        Class<?>[] types = k.getParameterTypes();
        Object[] args = new Object[types.length];
        int numbers = 0;
        for (int i = 0; i < args.length; i++) {
            if (types[i] == int.class) args[i] = numbers++ == 0 ? vendor : numbers == 2 ? product : 0;
            else if (types[i] == boolean.class) args[i] = false;
            else if (types[i] == String.class) args[i] = name;
            else if (types[i].isArray()) args[i] = Array.newInstance(types[i].getComponentType(), 0);
        }
        Object b = k.newInstance(args);
        for (Method m : builder.getDeclaredMethods()) {
            if (!m.getName().equals("build")) continue;
            m.setAccessible(true);
            Object reader = Proxy.newProxyInstance(builder.getClassLoader(), new Class<?>[]{m.getParameterTypes()[0]},
                    (p, q, a) -> q.getReturnType() == boolean.class ? false : null);
            return (UsbDevice) m.invoke(b, reader);
        }
        throw new NoSuchMethodException("UsbDevice.Builder.build");
    }
}
