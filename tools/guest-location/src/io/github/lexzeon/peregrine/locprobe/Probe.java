package io.github.lexzeon.peregrine.locprobe;

import android.app.Activity;
import android.content.Context;
import android.location.Location;
import android.location.LocationListener;
import android.location.LocationManager;
import android.os.Bundle;
import android.util.Log;

/** 开着时每秒向 GPS 要一次位置，收到的原样记进 logcat，主机用 logcat -s PeregrineLoc 对照。 */
public class Probe extends Activity implements LocationListener {
    private LocationManager manager;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        manager = (LocationManager) getSystemService(Context.LOCATION_SERVICE);
        manager.requestLocationUpdates(LocationManager.GPS_PROVIDER, 1000L, 0f, this);
        Log.i("PeregrineLoc", "requested");
    }

    @Override
    protected void onDestroy() {
        manager.removeUpdates(this);
        super.onDestroy();
    }

    @Override
    public void onLocationChanged(Location l) {
        Log.i("PeregrineLoc", "fix lat=" + l.getLatitude() + " lon=" + l.getLongitude() + " alt=" + l.getAltitude()
                + " speed=" + l.getSpeed() + " bearing=" + l.getBearing() + " acc=" + l.getAccuracy()
                + " time=" + l.getTime());
    }
}
