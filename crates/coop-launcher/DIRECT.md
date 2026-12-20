# Jugar sin Tailscale

El anfitrión elige **Host & play** o **Dedicated**. En **Invite friends → Internet** puede escribir la IPv4 pública o pulsar **Detect via ipify**. Solo al pulsar se consulta https://api.ipify.org por HTTPS con curl. El servicio ve la IP de salida. No recibe la clave de la partida. La consulta no comprueba el puerto.

## Apertura automática

Elige **Internet** antes de iniciar la sesión. Al seleccionar esa pestaña queda activado **Auto-open UDP on host (UPnP)**. Marca **Also TCP** solo si vas a sincronizar partidas. Pulsa **Generate** y luego **Start hosting**. Espera la confirmación del router y comparte **Copy IP** y **Copy key** por privado. Si ya iniciaste el servidor puedes pulsar **Open temporary UDP port**. El botón **Close router ports** permite cancelar la apertura sin detener la partida.

El launcher solicita reglas UPnP de 120 segundos, las renueva cada 50 y pide eliminarlas al parar el servidor o cerrar la ventana. Si hay un cierre forzado, su caducidad depende del router. Si falla la eliminación revisa las reglas con el prefijo LARP-. El launcher comprueba la identidad de cada regla antes de eliminarla. No solicita reglas permanentes. En caso de fallo de TCP revierte también el UDP solicitado. Los invitados y el arranque en modo LAN o Tailscale no necesitan UPnP.

El aviso de cortafuegos es orientativo. No diagnostica un bloqueo ni modifica reglas del sistema. En Windows abre el panel del cortafuegos y en Linux muestra ayuda para UFW. Las reglas manuales deben retirarse a mano.

## Alternativa manual para el anfitrión

1. Reserva en tu router la dirección de red local del PC. Comprueba que coincida con la interfaz que quieres usar, especialmente si tienes una VPN.
2. En la sección de redirección de puertos del router, dirige **UDP 27060** al mismo puerto de ese PC y permite el tráfico entrante correspondiente en el cortafuegos. Si cambias el puerto en el launcher, usa ese número en ambos sitios. Añade **TCP** en el mismo puerto únicamente si vas a sincronizar partidas guardadas. No hace falta usar DMZ ni desactivar el cortafuegos.
3. Pulsa **Generate** para crear una clave nueva, **Start hosting** y después **Copy IP**. Envía la dirección y la clave de **Copy key** por privado a tus amigos. El archivo local larp-coop-launcher.ini contiene la clave. No lo compartas.
4. Si necesitas iniciar el juego, usa **Launch game** tras seleccionar su carpeta en **Settings**. En modo dedicado solo se inicia el servidor.
5. Cuando termines, detén la sesión y elimina las reglas si no las necesitas.

## Invitados

Elige **Join**. Pega la dirección completa en **Server address**, escribe la clave en **Session key** y pulsa **Connect**. Si la dirección contiene un puerto, ese puerto tiene prioridad. No tienes que abrir puertos en tu router.

## Si no conecta

- Prueba desde otra conexión a Internet. Para equipos del mismo router utiliza **LAN**.
- Comprueba que todos tengan la misma versión y clave, y que el anfitrión esté activo. Una prueba web de TCP no comprueba el tráfico UDP del juego.
- Compara la IPv4 WAN del router con la detectada. Si son distintas, revisa si hay una VPN, dos routers o CGNAT. Con CGNAT solicita una IPv4 pública al proveedor o utiliza Tailscale. El launcher no cambia el router.
- La conexión directa evita depender de una red superpuesta. La latencia sigue dependiendo de la ruta entre los jugadores.
