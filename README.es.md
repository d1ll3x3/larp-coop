<p align="center">
  <img src="docs/brand/banner.webp" width="100%" alt="LARP CO-OP">
</p>

<p align="center">
  <strong>Comparte coche, escapa de la policía y revive a tus compañeros.</strong><br>
  Cooperativo para <strong>larp</strong> entre Windows y Linux con Proton.
</p>

<p align="center">
  <a href="README.md"><strong>English</strong></a> ·
  <a href="#primera-partida">Guía rápida</a> ·
  <a href="https://github.com/d1ll3x3/larp-coop/releases">Versiones</a> ·
  <a href="https://github.com/d1ll3x3/larp-coop/issues/new/choose">Informar de un fallo</a>
</p>

## Juega a la beta

> **Beta 4 RC8** · Tráfico híbrido, ajuste de inclinación y confirmación de asientos activos por defecto. Persisten algunos tirones, ruedas hundidas y pasajeros en T. Actualizad todos los clientes y el servidor juntos.

De 2 a 4 jugadores. Podéis viajar en el mismo vehículo o conducir por separado. Cuando estáis cerca compartís tráfico, persecuciones, clima y hora del día. Si alguien cae, acércate para reanimarlo.

| Plataforma | Descarga · 2.0.0-beta.4.8 | Abre tras descomprimir |
| :--- | :--- | :--- |
| **Windows** · x64 | [ZIP para Windows](https://github.com/d1ll3x3/larp-coop/releases/download/v2.0.0-beta.4.8/larp-coop-windows-x86_64.zip) | `coop-launcher.exe` |
| **Linux** · x64 + Proton | [tar.gz para Linux](https://github.com/d1ll3x3/larp-coop/releases/download/v2.0.0-beta.4.8/larp-coop-linux-x86_64.tar.gz) | `./coop-launcher` |

[Notas de la versión](https://github.com/d1ll3x3/larp-coop/releases/tag/v2.0.0-beta.4.8) · [Sumas de comprobación SHA-256](https://github.com/d1ll3x3/larp-coop/releases/download/v2.0.0-beta.4.8/PACKAGES-SHA256SUMS.txt)

> [!IMPORTANT]
> Cada jugador necesita una instalación funcional de **larp**, sus propios archivos del juego para la **versión 1.0.2.1** y la misma versión del mod. Haz una copia de seguridad de tus partidas. Recomendamos empezar en modo libre con dos personas. Las plazas adicionales y las misiones de historia son experimentales.

## Primera partida

1. **Instala el mod.** Cierra el juego, extrae el paquete en su propia carpeta y abre el launcher. Selecciona la carpeta de larp y pulsa **Install Mod DLL**.
2. **Elige quién aloja la partida.** Esa persona selecciona **Host Server + Play**, inicia el servidor y el cliente y comparte por privado la dirección y la clave de sesión. El puerto predeterminado es `27060/UDP`.
3. **Conecta al resto del grupo.** Los demás seleccionan **Connect to Server** e introducen dirección, puerto y clave. Usad nombres distintos, especialmente si compartís red.
4. **Entrad al juego.** Pulsad **Launch Game** en cada equipo. Reuníos a pie y luego subid al mismo coche. El menú cooperativo se abre con **F1**.

<details>
<summary><strong>Personajes, vestuario y fallos conocidos</strong></summary>

- **Primary** y **Secondary** son las plazas de historia. Los jugadores tercero y cuarto se muestran como NPC a los demás. El cambio local a NPC está desactivado para proteger el teléfono y el inventario.
- Guarda la ropa y el pelo con **F1 → LOOK → SAVE LOOK** y restaura el aspecto en el mismo modelo.
- Actualizad todos al protocolo 30, incluido el servidor. En modo Full se comparten las entidades activas del servidor. La densidad visible depende del motor. Siguen en pruebas el tráfico urbano, los cambios de conductor y la estabilidad.
- La campaña cooperativa completa sigue en pruebas, incluido el progreso de las misiones y sus recompensas.

</details>

<details>
<summary><strong>Actualizaciones y diagnóstico</strong></summary>

Con el juego cerrado, pulsa **Check Updates**. Actualizad el servidor y todos los clientes juntos. Si conectáis pero no os veis, comprobad que el launcher apunta a la instalación de larp que estáis usando y que la DLL está actualizada.

Si podéis reproducir el problema, [abrid una incidencia](https://github.com/d1ll3x3/larp-coop/issues/new/choose). Indicad las plataformas, los roles y qué hicisteis justo antes del fallo. Revisad los registros antes de adjuntarlos y eliminad claves, direcciones y rutas personales.

</details>

## Desarrollo

El mod se comunica con un cliente local escrito en Rust. Este cliente se conecta al servidor por UDP. El servidor coordina los roles y el control de los vehículos. El juego ejecuta la física y la inteligencia artificial locales.

| Qué buscas | Dónde encontrarlo |
| :--- | :--- |
| Código de la versión descargable | [Beta.4 RC8](https://github.com/d1ll3x3/larp-coop/tree/v2.0.0-beta.4.8) · [Pruebas de tráfico](https://github.com/d1ll3x3/larp-coop/blob/v2.0.0-beta.4.8/qa/RC7_PROGRESS.md) |
| Desarrollo de la v2 | [Rama main](https://github.com/d1ll3x3/larp-coop/tree/main) |
| Código original 0.4.0 | [Arquitectura, compilación y pruebas](LEGACY.md) · [Hoja de ruta](ROADMAP.md) |

## Créditos

[Conoce los proyectos que han contribuido a LARP Co-op](NOTICE.md#project-credits) y cómo nos han servido para trabajar en el movimiento, el tráfico, las misiones y las pruebas de red.

---

<img align="left" src="docs/brand/logo.png" width="58" alt="Emblema de LARP Co-op">

**Proyecto independiente de la comunidad** · [GPL-3.0-or-later](LICENSE) · [Avisos de terceros](NOTICE.md)<br>
No incluye archivos del juego ni está afiliado a su desarrolladora o distribuidora.
