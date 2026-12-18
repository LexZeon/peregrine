package android.location;

public class LocationManager {
    public static final String GPS_PROVIDER = "gps";
    public void requestLocationUpdates(String provider, long minTimeMs, float minDistanceM, LocationListener listener) {
        throw new RuntimeException("Stub!");
    }
    public void removeUpdates(LocationListener listener) { throw new RuntimeException("Stub!"); }
}
